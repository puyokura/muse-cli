//! `muse` — Meta Muse (Hatch) from the command line, with an MCP mode.
//!
//! The CLI is the primary interface; `muse mcp` serves the same capability set
//! over the Model Context Protocol on stdio for agent hosts.
//!
//! Everything the CLI needs is reachable through the encrypted Hatch gateway
//! (`wss://<vm>.metaaivm.com/v1/noise`, Noise XX + protobuf) plus two HTTP
//! surfaces: `muse.ai/api/*` (cookies + CSRF) for login and gate credentials,
//! and `hatch-api.meta.ai/hatch/*` (abra bearer) for account data.

mod cli;
mod client;
mod doctor;
mod exit;
mod http;
mod mcp;
mod noise;
mod peers;
mod quota;
mod relay;
mod slash;
mod thread;
mod tools;
mod transport;
mod usage;
mod wire;

use anyhow::{anyhow, bail, Context, Result};
use cli::Args;
use client::MuseClient;
use futures_util::FutureExt;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

const DEFAULT_REPLY_TIMEOUT: u64 = 180;

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("MUSE_MCP_LOG")
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();

    let raw: Vec<String> = std::env::args().skip(1).collect();
    let json_output = exit::wants_json(&raw);
    let result = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("failed to start the async runtime")
        .map_err(|err| exit::local(format!("{err:#}")))
        .and_then(|runtime| runtime.block_on(run(raw)));

    match result {
        Ok(()) => {
            flush_streams();
            std::process::exit(exit::EXIT_OK);
        }
        Err(err) => {
            if let Some(code) = exit::silent_code(&err) {
                flush_streams();
                std::process::exit(code);
            }
            let kind = exit::classify(&err);
            if json_output {
                eprintln!(
                    "{}",
                    cli::render(&exit::error_json(kind, format!("{err:#}")))
                );
            } else {
                eprintln!("Error: {err:?}");
            }
            flush_streams();
            std::process::exit(kind.exit_code());
        }
    }
}

/// `process::exit` skips destructors, so flush the handles explicitly.
fn flush_streams() {
    use std::io::Write;
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
}

async fn run(raw: Vec<String>) -> Result<()> {
    // `--state` is global: pull it out before command parsing.
    let mut state_path = http::default_state_path();
    // Remember that the flag was used, not just where it pointed: the doctor
    // reports which of the four sources won, and a path comparison cannot tell
    // "--state chose this" from "the environment chose the same path".
    let mut state_from_flag = false;
    let mut filtered: Vec<String> = Vec::with_capacity(raw.len());
    let mut index = 0usize;
    while index < raw.len() {
        if raw[index] == "--state" {
            let value = raw
                .get(index + 1)
                .ok_or_else(|| anyhow!("--state requires a path"))?;
            state_path = PathBuf::from(value);
            state_from_flag = true;
            index += 2;
            continue;
        }
        if let Some(value) = raw[index].strip_prefix("--state=") {
            state_path = PathBuf::from(value);
            state_from_flag = true;
            index += 1;
            continue;
        }
        filtered.push(raw[index].clone());
        index += 1;
    }

    // `--json` is global, so accept it before the special help/version
    // commands too: `muse --json version` must behave like `muse version --json`.
    let mut head = 0usize;
    while matches!(filtered.get(head).map(String::as_str), Some("--json")) {
        head += 1;
    }
    let head_command = filtered.get(head).map(String::as_str);
    if head == filtered.len() || matches!(head_command, Some("help" | "--help" | "-h")) {
        if exit::wants_json(&filtered) {
            println!(
                "{}",
                cli::render(&json!({
                    "name": "muse",
                    "version": env!("CARGO_PKG_VERSION"),
                    "help": help_text(),
                }))
            );
        } else {
            print!("{}", help_text());
        }
        return Ok(());
    }
    if matches!(head_command, Some("version" | "--version" | "-V")) {
        if exit::wants_json(&filtered) {
            println!(
                "{}",
                cli::render(&json!({
                    "name": "muse",
                    "version": env!("CARGO_PKG_VERSION"),
                }))
            );
        } else {
            println!("muse {}", env!("CARGO_PKG_VERSION"));
        }
        return Ok(());
    }

    let args = Args::parse(&filtered)?;
    let client = Arc::new(MuseClient::new(state_path)?);

    let command = args.positionals.first().cloned().unwrap_or_default();
    reject_unknown_flags(&command, &args)?;
    match command.as_str() {
        "mcp" | "serve" | "stdio" => mcp::Server::new(client).serve_stdio().await,
        "login" => cmd_login(&client, &args).await,
        "logout" => cmd_logout(&client).await,
        "status" => cmd_status(&client).await,
        "ping" => cmd_ping(&client).await,
        "model" => cmd_model(&client).await,
        "peers" => cmd_peers(&client, &args).await,
        "experiences" => cmd_experiences(&client, &args).await,
        "avatar" => cmd_avatar(&client, &args).await,
        "threads" => cmd_threads(&client, &args).await,
        "thread" => cmd_thread(&client, &args).await,
        "chat" | "ask" => cmd_chat(&client, &args).await,
        "doctor" => cmd_doctor(&client, &args, state_from_flag).await,
        "wake" => cmd_wake(&client).await,
        "relay" => cmd_relay(&client, &args).await,
        "history" => cmd_history(&client, &args).await,
        "cancel" => cmd_cancel(&client, &args).await,
        "fs" => cmd_fs(&client, &args).await,
        "goals" => cmd_goals(&client, &args).await,
        "settings" => cmd_settings(&client, &args).await,
        "quota" => cmd_quota(&client, &args).await,
        "slash" => cmd_slash(&client, &args).await,
        "usage" => cmd_usage(&client, &args).await,
        "raw" => cmd_raw(&client, &args).await,
        "rpc" => cmd_rpc(&client, &args).await,
        "service" => cmd_service(&client, &args).await,
        "approvals" => cmd_approvals(&client, &args).await,
        "web" => cmd_web(&client, &args).await,
        "tools" => print_tools(&args),
        "call" => cmd_call(&client, &args).await,
        other => bail!("unknown command `{other}`; run `muse help`"),
    }
}

/// Flags every command understands.
const GLOBAL_FLAGS: [&str; 4] = ["json", "state", "thread", "session"];

/// Refuse a flag the chosen command does not read.
///
/// Without this, `muse history --muse-session <id>` silently returned the
/// primary chat: the typo and the unsupported flag were both discarded, and the
/// caller saw data that looked like an answer. A rejected flag is cheap; a
/// wrong conversation returned as if it were the right one is not.
fn reject_unknown_flags(command: &str, args: &Args) -> Result<()> {
    let known: &[&str] = match command {
        "status" | "ping" | "model" | "avatar" | "logout" | "tools" => &[],
        "peers" => &["confirm"],
        "experiences" => &[],
        "login" => &["start", "finish", "region"],
        "threads" => &["all"],
        "thread" => &["confirm"],
        "chat" | "ask" => &["no-wait", "image", "file", "timeout", "stdin"],
        "doctor" => &["live"],
        "wake" => &[],
        "quota" => &[],
        "slash" => &["list", "timeout"],
        "usage" => &["timeout"],
        "relay" => &[
            "muse-session",
            "dsh-session",
            "dsh-model",
            "image",
            "file",
            "timeout",
            "poll",
            "stdin",
        ],
        "history" => &["limit", "follow", "interval", "until-idle", "count"],
        "cancel" => &[],
        "fs" => &[
            "recursive",
            "confirm",
            "offset",
            "len",
            "base64",
            "ext",
            "preset",
        ],
        "goals" => &[
            "all",
            "title",
            "summary",
            "description",
            "status",
            "emoji",
            "momentum",
            "confirm",
        ],
        "settings" => &[],
        "raw" => &["method", "out", "timeout", "body", "json-file", "set"],
        "rpc" | "service" => &["body", "json-file", "set", "confirm"],
        "approvals" => &[
            "confirm",
            "limit",
            "verbose",
            "pending-only",
            "all",
            "subject",
            "dry-run",
        ],
        "web" => &["body", "csrf", "json-file", "set"],
        "call" => &["body", "json-file", "set"],
        _ => return Ok(()),
    };
    for name in args.supplied() {
        if GLOBAL_FLAGS.contains(&name.as_str()) || known.contains(&name.as_str()) {
            continue;
        }
        let mut all: Vec<&str> = GLOBAL_FLAGS.to_vec();
        all.extend_from_slice(known);
        all.sort();
        all.dedup();
        bail!(
            "unknown flag `--{name}` for `muse {command}`; known flags: {}",
            all.join(", ")
        );
    }
    Ok(())
}

fn help_text() -> String {
    format!(
        "\
muse {version} — Meta Muse (Hatch) CLI, with an MCP server mode

USAGE
  muse <command> [subcommand] [args] [--flags]

CHAT
  muse chat [prompt...]              Send a prompt and print the reply
  muse chat --stdin [...]            Read the prompt from stdin
  muse chat --thread <name> [...]    Run inside a named sub-chat
  muse relay <prompt...>             Send with DSH<->Muse correlation headers
  muse relay --stdin ...             Read the relay prompt from stdin
  muse chat --file <path> [...]      Attach a file (stored in the workspace)
  muse chat --image <path> [...]     Attach an image (viewed inline)
  muse doctor [--live] [--json]     Check state, auth, and the gateway
  muse wake                         Wake the VM from idle sleep
  muse quota [--json]              Subscription tier, usage %, reset time, top-up
  muse slash [--list] [CMD [args]] Documented /commands: status, compact, clear, usage
  muse usage [--json]              Exact token counters plus quota fields
  muse approvals list [--verbose] [--pending-only] [--json]
                                     Compact list by default; --verbose for the full objects
  muse approvals show <id>           One approval, complete
  muse approvals decide <id>... <decision> [--confirm]
                                     One or many ids in a single batch request
  muse approvals decide --all <decision> [--confirm] [--dry-run]
                                     Every pending approval, one batch request
  muse approvals decide --all --subject tool.hooks <decision>
                                     Only pending approvals of that policy subject
  muse ask <prompt...>               Alias of chat
  muse threads [--all]               List primary chat and sub-chats
  muse thread new <name> [prompt...] Create a sub-chat
  muse thread <action> <name>        rename|pin|unpin|archive|unarchive|delete
  muse history [--thread N] [--limit N]
  muse cancel <session-id>

WORKSPACE FILES (direct gateway file API)
  muse fs ls [path]             muse fs stat <path>
  muse fs cat <path> [--offset N] [--len N] [--base64]
  muse fs get <remote> <local>  muse fs put <local> <remote>
  muse fs mkdir <path> [--recursive]
  muse fs mv <from> <to>        muse fs rm <path> [--recursive] [--confirm]
  muse fs search <query> [--ext md,txt]
  muse fs library [--preset recents|media|artifacts]

ACCOUNT
  muse status | ping | model | peers | avatar | settings read
  muse settings set-voice <voice-id>
  muse goals list|get|create|update|delete
  muse web <METHOD> /api/... [--body JSON] [--json-file F] [--csrf]

LOW LEVEL
  muse rpc <METHOD> <path> [--body JSON] [--json-file F] [--confirm]
  muse tools            List MCP tool names
  muse call <tool> [--body JSON]
  muse mcp              Serve MCP over stdio
  muse login <contact> [region]     Interactive OTP login
  muse login --start <contact>      Send OTP only
  muse login --finish <code>        Complete OTP

RELAY HEADERS
  --muse-session ID   Muse conversation the prompt is delivered to
  --dsh-session ID    DSH session that issued this turn
  --dsh-model NAME    Model the sending DSH turn is running on (or DSH_MODEL)
  Env fallback: MUSE_SESSION_ID / DSH_SESSION_ID / DSH_MODEL. A flag and its
  variable must agree; a disagreement is refused rather than overridden.
  Values must be non-empty, <= 256 chars, and free of control characters.

REQUEST BODY JSON
  --set key=value        First choice: no quote characters, so no shell can
                         mangle it. Repeatable. true/false/null and integers
                         are typed; a,b,c becomes an array.
  --json-file PATH       Second choice: exact bytes from a file (UTF-8).
  --body JSON            Only when the shell preserves quotes (bash, cmd).
  --body -               Read UTF-8 JSON from stdin.

  Windows PowerShell 5.1 mangles both routes: it strips double quotes even
  inside single quotes before a native process sees the argument:
      single-quoted JSON  ->  quotes stripped, so the JSON is invalid
  and it defaults $OutputEncoding to us-ascii, which rewrites non-ASCII to '?'
  on the way into a pipe. Use --set or --json-file there. `--json` is the
  output switch, not a JSON input flag.

GLOBAL
  --json         JSON to stdout; errors as JSON on stderr (all commands)
  --state PATH   Session file (default: OS config dir/muse-mcp/session.json)
  --thread NAME  Target a named sub-chat

EXIT CODES
  0 success   1 local I/O, state, or doctor fail   2 usage/validation
  3 auth      4 API/remote error                   5 network/transport
  6 partial/unknown outcome

  With --json, an error is {{\"ok\":false,\"error\":{{\"code\":\"usage\",
  \"message\":\"...\",\"exit_code\":2}}}} on stderr. Codes: local, usage, auth, api,
  network, partial.

ENVIRONMENT
  MUSE_MCP_STATE   Override the session file path (checked first)
  MUSE_STATE       Same, product-wide spelling; used when the above is unset
  MUSE_MCP_LOG     tracing filter, e.g. muse_mcp=debug
",
        version = env!("CARGO_PKG_VERSION")
    )
}

fn print_tools(args: &Args) -> Result<()> {
    let tools = tools::definitions();
    if args.has("json") {
        let names: Vec<Value> = tools
            .iter()
            .filter_map(|tool| tool.get("name").cloned())
            .collect();
        println!("{}", cli::render(&json!({ "tools": names })));
        return Ok(());
    }
    for tool in tools {
        if let Some(name) = tool.get("name").and_then(Value::as_str) {
            println!("{name}");
        }
    }
    Ok(())
}

fn reply_timeout(args: &Args) -> Result<Duration> {
    Ok(Duration::from_secs(
        args.flag_u64("timeout")?
            .unwrap_or(DEFAULT_REPLY_TIMEOUT)
            .max(5),
    ))
}

fn thread_name(args: &Args) -> Result<Option<String>> {
    thread::normalise(args.flag("thread"))
}

/// A raw session id given with `--session`.
///
/// Relay work targets session ids that were handed to us; those are not named
/// threads, so they cannot go through `--thread`. Every command that reads or
/// writes a conversation accepts this flag, and a value that is not a UUID is
/// refused rather than looked up.
fn session_flag(args: &Args) -> Result<Option<String>> {
    let Some(raw) = args
        .flag("session")
        .or_else(|| args.flag("muse-session"))
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Ok(None);
    };
    if !crate::relay::is_uuid(raw) {
        bail!("--session expects a lower-case session UUID; got `{raw}`");
    }
    Ok(Some(raw.to_string()))
}

/// Resolve `--thread` to a session id, refusing to invent one.
///
/// `--session` takes precedence: it names a conversation directly, so there is
/// nothing to look up.
async fn resolve_thread(
    client: &MuseClient,
    args: &Args,
) -> Result<(Option<String>, Option<String>)> {
    if let Some(session_id) = session_flag(args)? {
        return Ok((Some(session_id), None));
    }
    let Some(name) = thread_name(args)? else {
        return Ok((None, None));
    };
    let resolved = thread::resolve(client, Some(&name)).await?;
    if !resolved.exists {
        return Err(thread::missing_error(&name));
    }
    // Show the server-side title (which carries the `[name]` decoration) when
    // it exists, so the output matches what the app displays.
    let label = resolved.label();
    Ok((resolved.session_id, Some(label)))
}

/// Ask on the terminal and return the trimmed answer.
fn prompt(message: &str) -> Result<String> {
    use std::io::Write;
    eprint!("{message}");
    std::io::stderr().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(answer.trim().to_string())
}

/// Pick the second factor to confirm.
///
/// The code is sent together with one method id, so with several methods the
/// user has to say which one the code will come from.
fn choose_two_factor(methods: &[http::TwoFactorMethod]) -> Result<&http::TwoFactorMethod> {
    if let [only] = methods {
        return Ok(only);
    }
    for (index, method) in methods.iter().enumerate() {
        match &method.contact {
            Some(contact) => eprintln!("{}. {} ({contact})", index + 1, method.label),
            None => eprintln!("{}. {}", index + 1, method.label),
        }
    }
    two_factor_numbered(methods, &prompt("Choose the two-factor method: ")?)
}

/// Resolve the number typed against the list, which starts at 1.
fn two_factor_numbered<'a>(
    methods: &'a [http::TwoFactorMethod],
    answer: &str,
) -> Result<&'a http::TwoFactorMethod> {
    answer
        .parse::<usize>()
        .ok()
        .and_then(|number| methods.get(number.checked_sub(1)?))
        .ok_or_else(|| anyhow!("no two-factor method numbered `{answer}`"))
}

async fn cmd_login(client: &Arc<MuseClient>, args: &Args) -> Result<()> {
    let contact = args.flag("start").or_else(|| args.flag("finish"));
    let mut http = client.http_mut().await;

    if let Some(code) = args.flag("finish") {
        http::require_two_factor_done(&http.confirm_otp(code).await?)?;
        let saved = http.save_account().await?;
        let check = http.auth_check().await?;
        println!(
            "{}",
            tools::render_public(&json!({
                "signed_in": check.get("ok").and_then(Value::as_bool).unwrap_or(false),
                "save_account": saved,
                "auth_check": check,
            }))
        );
        return Ok(());
    }

    let Some(contact) = contact else {
        // Interactive form: `muse login <contact> [region]`
        let contact = args.positional(1, "contact")?;
        let region = args.positional_opt(2).unwrap_or_else(|| "US".to_string());
        http.restart_login().await?;
        let sent = http.send_otp(&contact, &region).await?;
        // Keep stdout machine-readable: the prompt belongs on stderr, and the
        // final JSON includes the send result instead of printing a second
        // document before the code is entered.
        eprint!("Enter the code: ");
        use std::io::Write;
        std::io::stderr().flush()?;
        let mut code = String::new();
        std::io::stdin().read_line(&mut code)?;
        let code = code.trim().to_string();
        if code.is_empty() {
            bail!("no code entered");
        }
        let step = http.confirm_otp(&code).await?;
        let methods = http::two_factor_methods(&step)?;
        if !methods.is_empty() {
            let method = choose_two_factor(&methods)?;
            let code = match method.kind {
                http::TwoFactorKind::AuthenticatorApp => {
                    prompt("Enter the authenticator app code: ")?
                }
                http::TwoFactorKind::Sms => {
                    http.send_two_factor_code(&method.id).await?;
                    prompt("Enter the code sent by SMS: ")?
                }
            };
            if code.is_empty() {
                bail!("no code entered");
            }
            http.confirm_two_factor(&method.id, &code).await?;
        }
        let saved = http.save_account().await?;
        let check = http.auth_check().await?;
        let signed_in = check.get("ok").and_then(Value::as_bool).unwrap_or(false);
        println!(
            "{}",
            tools::render_public(&json!({
                "sent": sent,
                "signed_in": signed_in,
                "save_account": saved,
                "auth_check": check,
            }))
        );
        if !signed_in {
            return Err(exit::auth(
                "the session did not validate after the login; run `muse login` again",
            ));
        }
        return Ok(());
    };

    let region = args
        .positional_opt(2)
        .or_else(|| args.flag("region").map(str::to_string))
        .unwrap_or_else(|| "US".to_string());
    http.restart_login().await?;
    let sent = http.send_otp(&contact, &region).await?;
    println!("{}", tools::render_public(&sent));
    Ok(())
}

async fn cmd_logout(client: &Arc<MuseClient>) -> Result<()> {
    client.disconnect().await;
    let mut http = client.http_mut().await;
    let result = http.logout().await?;
    println!(
        "{}",
        tools::render_public(&json!({ "signed_out": true, "result": result }))
    );
    Ok(())
}

async fn cmd_status(client: &Arc<MuseClient>) -> Result<()> {
    let check = {
        let mut http = client.http_mut().await;
        http.auth_check().await?
    };
    println!(
        "{}",
        tools::render_public(&json!({
            "state_path": client.state_path().display().to_string(),
            "signed_in": check.get("ok").and_then(Value::as_bool).unwrap_or(false),
            "auth_check": check,
        }))
    );
    Ok(())
}

async fn cmd_ping(client: &Arc<MuseClient>) -> Result<()> {
    println!("{}", cli::render(&client.ping().await?));
    Ok(())
}

async fn cmd_model(client: &Arc<MuseClient>) -> Result<()> {
    println!("{}", cli::render(&client.model().await?));
    Ok(())
}

async fn cmd_peers(client: &Arc<MuseClient>, args: &Args) -> Result<()> {
    let action = args.positional_opt(1).unwrap_or_else(|| "list".to_string());
    match action.as_str() {
        "list" | "ls" => {
            let value = client.peers().await?;
            if args.has("json") {
                println!("{}", cli::render(&value));
            } else {
                println!("{}", peers::render_table(&value));
            }
        }
        "inbox" => {
            let value = client.peers_inbox().await?;
            if args.has("json") {
                println!("{}", cli::render(&value));
            } else {
                println!("{}", peers::render_inbox(&value));
            }
        }
        "invites" => {
            let value = client.peers_invites().await?;
            if args.has("json") {
                println!("{}", cli::render(&value));
            } else {
                println!("{}", peers::render_invites(&value));
            }
        }
        "clip" => {
            let muse_id = args.positional(2, "muse_id")?;
            let clip_id = args.positional(3, "clip_id")?;
            if !args.has("confirm") {
                bail!("sending a clip changes the peer relationship; add --confirm to send it");
            }
            println!(
                "{}",
                cli::render(&client.peer_pair_clip(&muse_id, &clip_id).await?)
            );
        }
        other => bail!("unknown peers action `{other}`; expected list, inbox, invites or clip"),
    }
    Ok(())
}

async fn cmd_experiences(client: &Arc<MuseClient>, args: &Args) -> Result<()> {
    let action = args.positional(1, "search|details|availability")?;
    let value = match action.as_str() {
        "search" => {
            let query = args
                .rest_joined(2)
                .ok_or_else(|| anyhow!("muse experiences search needs a query"))?;
            client.experiences_search(&query).await?
        }
        "details" => {
            let search_ref = args.positional(2, "search_ref")?;
            let result_ref = args.positional(3, "result_ref")?;
            client.experiences_details(&search_ref, &result_ref).await?
        }
        "availability" => {
            let options_ref = args.positional(2, "options_ref")?;
            client.experiences_availability(&options_ref).await?
        }
        other => {
            bail!("unknown experiences action `{other}`; expected search, details or availability")
        }
    };
    println!("{}", cli::render(&value));
    Ok(())
}

async fn cmd_avatar(client: &Arc<MuseClient>, _args: &Args) -> Result<()> {
    println!("{}", cli::render(&client.avatar_eligibility().await?));
    Ok(())
}

async fn cmd_threads(client: &Arc<MuseClient>, args: &Args) -> Result<()> {
    let sessions = client.sessions().await?;
    let rows = thread::parse_sessions(&sessions);
    let names = thread::name_index(&rows);
    let mut summary = thread::summarise(&rows);
    if !args.has("all") {
        if let Some(object) = summary.as_object_mut() {
            object.remove("other");
        }
    }
    // Annotate derived names so `--thread` strings are discoverable from ids.
    if let Some(object) = summary.as_object_mut() {
        for key in ["primary", "threads", "other"] {
            if let Some(entries) = object.get_mut(key).and_then(Value::as_array_mut) {
                for entry in entries.iter_mut() {
                    if let Some(id) = entry.get("session_id").and_then(Value::as_str) {
                        if let Some(name) = names.get(id) {
                            if let Some(map) = entry.as_object_mut() {
                                map.insert(
                                    "derived_name".to_string(),
                                    json!(thread::clean_title(name)),
                                );
                            }
                        }
                    }
                }
            }
        }
    }
    if args.has("json") {
        println!("{}", cli::render(&summary));
        return Ok(());
    }

    // Compact table for humans; the JSON form above stays lossless.
    let render_rows = |label: &str, entries: &Value| {
        let Some(items) = entries.as_array() else {
            return;
        };
        for entry in items {
            let id = entry
                .get("session_id")
                .and_then(Value::as_str)
                .unwrap_or("-");
            let title = entry.get("title").and_then(Value::as_str).unwrap_or("");
            let derived = entry
                .get("derived_name")
                .and_then(Value::as_str)
                .unwrap_or("");
            let flags = {
                let mut parts: Vec<&str> = Vec::new();
                if entry
                    .get("archived")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    parts.push("archived");
                }
                if entry
                    .get("pinned")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    parts.push("pinned");
                }
                parts.join(",")
            };
            let shown = if derived.is_empty() { title } else { derived };
            println!(
                "{label:<8} {short}  {shown}  {flags}",
                short = &id[..id.len().min(8)],
                shown = cli::ellipsis(shown, 48),
            );
        }
    };

    if let Some(primary) = summary.get("primary") {
        render_rows("primary", primary);
    }
    if let Some(threads) = summary.get("threads") {
        render_rows("thread", threads);
    }
    if args.has("all") {
        if let Some(other) = summary.get("other") {
            render_rows("other", other);
        }
    }
    Ok(())
}

async fn cmd_thread(client: &Arc<MuseClient>, args: &Args) -> Result<()> {
    let action = args.positional(1, "action")?;
    let name = args.positional(2, "name")?;
    thread::validate_name(&name)?;

    match action.as_str() {
        "new" | "create" => {
            let opening = args.rest_joined(3);
            let summary =
                thread::ensure(client, &name, opening.as_deref(), reply_timeout(args)?).await?;
            println!(
                "{}",
                cli::render(&json!({
                    "created": true,
                    "thread": name,
                    "session_id": summary.session_id,
                    "title": summary.title,
                    "hint": format!("use --thread {name} to target it"),
                }))
            );
            Ok(())
        }
        other => {
            let resolved = thread::resolve(client, Some(&name)).await?;
            if !resolved.exists {
                return Err(thread::missing_error(&name));
            }
            let session_id = resolved.session_id.expect("named thread has an id");
            let mut body = json!({ "session_id": session_id });
            let path = match other {
                "rename" => {
                    let title = args
                        .rest_joined(3)
                        .ok_or_else(|| anyhow!("muse thread rename <name> <new title>"))?;
                    body["title"] = json!(title);
                    "/api/session/rename"
                }
                "pin" => {
                    body["method"] = json!("/api/session/pin");
                    "/api/session/pin"
                }
                "unpin" => {
                    body["method"] = json!("/api/session/unpin");
                    "/api/session/unpin"
                }
                "archive" => {
                    body["method"] = json!("/api/session/archive");
                    "/api/session/archive"
                }
                "unarchive" => {
                    body["method"] = json!("/api/session/unarchive");
                    "/api/session/unarchive"
                }
                "delete" => {
                    if !args.has("confirm") {
                        bail!("deleting a thread is irreversible; add --confirm");
                    }
                    body["method"] = json!("/api/session/delete");
                    "/api/session/delete"
                }
                unknown => bail!(
                    "unknown thread action `{unknown}`; \
                     expected new|rename|pin|unpin|archive|unarchive|delete"
                ),
            };
            println!(
                "{}",
                cli::render(&client.raw_rpc("POST", path, Some(body)).await?)
            );
            Ok(())
        }
    }
}

/// Attachments and their delivery form from `--image` / `--file`.
///
/// The two flags are mutually exclusive on purpose: mixing them would ask for a
/// shape the gateway has no single answer for, and silently picking one form
/// for the other's files is worse than an error.
fn chat_attachments(args: &Args) -> Result<(Vec<PathBuf>, client::AttachmentKind)> {
    let images: Vec<PathBuf> = args
        .flag_all("image")
        .into_iter()
        .map(PathBuf::from)
        .collect();
    let files: Vec<PathBuf> = args
        .flag_all("file")
        .into_iter()
        .map(PathBuf::from)
        .collect();

    match (images.is_empty(), files.is_empty()) {
        (false, false) => bail!(
            "pass --image or --file, not both: they are delivered differently \
             (viewed inline vs stored in the workspace)"
        ),
        (true, _) => Ok((files, client::AttachmentKind::File)),
        (_, true) => Ok((images, client::AttachmentKind::Image)),
    }
}

/// Send a documented slash command, or list them.
///
/// A slash command is a chat turn whose text starts with `/name`; the gateway
/// interprets it. Reaching for a private endpoint instead would be guessing at
/// an API the app does not expose, and a guessed route that happens to 404 would
/// look like "unsupported" rather than "not investigated".
async fn cmd_slash(client: &Arc<MuseClient>, args: &Args) -> Result<()> {
    if args.has("list") || args.positional_opt(1).is_none() {
        if args.has("json") {
            println!("{}", cli::render(&slash::list_json()));
        } else {
            println!("{}", slash::list_text());
        }
        return Ok(());
    }
    let name = args.positional(1, "command")?;
    let rest: Vec<String> = args.positionals.iter().skip(2).cloned().collect();
    let line = slash::build(&name, &rest)?;
    // Warn before sending: an undocumented name is still sent, but the caller
    // should know the server was asked to interpret something we cannot vouch for.
    if slash::find(&name).is_none() {
        eprintln!(
            "note: `{name}` is not one of the documented commands ({}); sending anyway",
            slash::COMMANDS
                .iter()
                .map(|command| command.name)
                .collect::<Vec<_>>()
                .join(" ")
        );
    }
    let (session_id, thread) = resolve_thread(client, args).await?;
    let outcome = client
        .ask_and_wait(
            &line,
            session_id.as_deref(),
            &[],
            client::AttachmentKind::File,
            reply_timeout(args)?,
            Duration::from_secs(2),
        )
        .await?;
    let text = outcome
        .reply
        .get("display_text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    println!(
        "{}",
        cli::render(&json!({
            "sent": line,
            "thread": thread,
            "session_id": outcome.session_id,
            "sent_message_id": outcome.sent_message_id,
            "reply": text,
        }))
    );
    Ok(())
}

/// Exact token counters, read from the `/status` command plus the subscription
/// payload for the quota fields.
///
/// The subscription API exposes only a percentage, so the counters come from the
/// command the app itself uses. Both sources are reported separately because
/// they measure different things.
async fn cmd_usage(client: &Arc<MuseClient>, args: &Args) -> Result<()> {
    let (session_id, thread) = resolve_thread(client, args).await?;
    let outcome = client
        .ask_and_wait(
            "/status",
            session_id.as_deref(),
            &[],
            client::AttachmentKind::File,
            reply_timeout(args)?,
            Duration::from_secs(2),
        )
        .await?;
    let reply = outcome
        .reply
        .get("display_text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if reply.trim().is_empty() {
        return Err(exit::api(format!(
            "/status returned no text; the counters are unavailable, so there is \
             nothing to report rather than zeroes"
        )));
    }
    let status = usage::parse_status(&reply);
    let quota = {
        let http = client.http_mut().await;
        let payload = http
            .stefi_get("/hatch/subscription?include=agreement,offers")
            .await?;
        usage::Quota::from_subscription(&payload)
    };
    if args.has("json") {
        println!("{}", cli::render(&usage::to_json(&status, &quota)));
    } else {
        println!("{}", usage::summarize(&status, &quota));
    }
    let _ = thread;
    Ok(())
}

/// Read the subscription payload and report the quota with its denominator.
///
/// The percentage alone is not the answer: it means nothing without the tier it
/// is measured against and the moment it resets. `--json` returns the raw
/// payload so a caller can read fields this summary does not name.
async fn cmd_quota(client: &Arc<MuseClient>, args: &Args) -> Result<()> {
    let http = client.http_mut().await;
    let payload = http
        .stefi_get("/hatch/subscription?include=agreement,offers")
        .await?;
    drop(http);
    if args.has("json") {
        println!("{}", cli::render(&payload));
    } else {
        println!("{}", quota::summarize(&payload));
    }
    Ok(())
}

/// Wake the VM from idle sleep.
///
/// `/api/hatch/vm/wake` answers 400 "Invalid vm_id" unless the body carries it,
/// so the value comes from the bootstrap instead of from the caller: the whole
/// point of this command is not having to dig that out by hand.
async fn cmd_wake(client: &Arc<MuseClient>) -> Result<()> {
    let mut http = client.http_mut().await;
    let bootstrap = http.bootstrap().await?;
    let vm_id = bootstrap.vm_id();
    drop(http);
    if vm_id.trim().is_empty() {
        return Err(exit::api(format!(
            "the bootstrap exposed no vm_id, so there is nothing to wake; \
             `muse doctor --live` shows what the session resolved"
        )));
    }
    let mut http = client.http_mut().await;
    let result = http.wake_vm(&vm_id).await;
    drop(http);
    match result {
        Ok(payload) => {
            println!(
                "{}",
                cli::render(&json!({ "vm_id": vm_id, "woken": true, "payload": payload }))
            );
            Ok(())
        }
        Err(err) => {
            println!(
                "{}",
                cli::render(&json!({ "vm_id": vm_id, "woken": false, "error": err.to_string() }))
            );
            Err(err)
        }
    }
}

/// Run the health checks and summarise each layer.
async fn cmd_doctor(client: &Arc<MuseClient>, args: &Args, state_from_flag: bool) -> Result<()> {
    let live = args.has("live");
    let report = doctor::diagnose(client, live, doctor::Origin { state_from_flag }).await?;
    if args.has("json") {
        println!("{}", cli::render(&report.to_json()));
    } else {
        println!("{}", report.to_text());
    }
    if report.failed() {
        // A non-zero exit is what a script checks; printing the reason above
        // is for the human. Both are needed, and the report is not repeated as
        // an error object on stderr.
        return Err(exit::silent(exit::EXIT_LOCAL));
    }
    Ok(())
}

async fn cmd_chat(client: &Arc<MuseClient>, args: &Args) -> Result<()> {
    let prompt = cli::prompt_from_args(args, "chat")?;
    let (session_id, name) = resolve_thread(client, args).await?;
    let (attachments, kind) = chat_attachments(args)?;

    if args.has("no-wait") {
        let events = client
            .ask(
                &prompt,
                session_id.as_deref(),
                &attachments,
                kind,
                reply_timeout(args)?,
            )
            .await?;
        println!(
            "{}",
            cli::render(&json!({
                "thread": name,
                "session_id": session_id,
                "events": events,
                "note": "--no-wait: only the submission acknowledgement is reported",
            }))
        );
        return Ok(());
    }

    let outcome = client
        .ask_and_wait(
            &prompt,
            session_id.as_deref(),
            &attachments,
            kind,
            reply_timeout(args)?,
            Duration::from_secs(2),
        )
        .await?;
    let replied = !outcome.reply.is_null();
    println!(
        "{}",
        cli::render(&json!({
            "thread": name,
            "session_id": outcome.session_id,
            "sent_message_id": outcome.sent_message_id,
            "replied": replied,
            "reply": outcome.reply,
        }))
    );
    Ok(())
}

/// Send one prompt to Muse with the relay correlation headers attached and
/// wait for the reply.
///
/// This is the dedicated entry point for DSH <-> Muse turns: it always sends
/// `museSessionId`, `dshSessionId`, and `dshModel` (by flag or environment) and
/// reports the triple back so the caller can log it against its own transcript.
async fn cmd_relay(client: &Arc<MuseClient>, args: &Args) -> Result<()> {
    let prompt = cli::prompt_from_args(args, "relay")?;

    let relay = relay_headers(args)?;
    // A named thread and an explicit destination must agree, or the block would
    // point at one conversation while the prompt lands in another.
    let (thread_session, name) = resolve_thread(client, args).await?;
    if let (Some(header_session), Some(thread_session)) = (&relay.muse_session_id, &thread_session)
    {
        if header_session != thread_session {
            bail!(
                "--muse-session ({header_session}) and the resolved thread ({thread_session}) point at different conversations"
            );
        }
    }

    let (attachments, kind) = chat_attachments(args)?;
    let envelope = relay::RelayEnvelope::resolve(
        relay
            .muse_session_id
            .as_deref()
            .or(thread_session.as_deref()),
        relay.dsh_session_id.as_deref(),
        relay.dsh_model.as_deref(),
        &prompt,
    )?;
    let headers = envelope.to_headers()?;
    let started = std::time::Instant::now();

    let outcome = client
        .ask_and_wait_with_headers(
            &envelope.body,
            Some(&envelope.muse_session_id),
            &attachments,
            kind,
            reply_timeout(args)?,
            Duration::from_secs(args.flag_u64("poll")?.unwrap_or(2).max(1)),
            &headers,
        )
        .await;

    let (delivered, detail) = match &outcome {
        Ok(outcome) => (true, outcome.sent_message_id.clone()),
        Err(err) => (false, Some(err.to_string())),
    };
    relay::write_audit(
        client.state_path(),
        &json!({
            "at_ms": relay::now_ms(),
            "tool": "muse relay",
            "museSessionId": envelope.muse_session_id,
            "dshSessionId": envelope.dsh_session_id,
            "dshModel": envelope.dsh_model,
            "delivered": delivered,
            "detail": detail,
        }),
    );

    let outcome = outcome?;

    let text = outcome
        .reply
        .get("display_text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    println!(
        "{}",
        cli::render(&json!({
            "relay": envelope.to_json(),
            "session_id": outcome.session_id,
            "sent_message_id": outcome.sent_message_id,
            "replied": !text.is_empty(),
            "text": text,
            "elapsed_ms": started.elapsed().as_millis() as u64,
            "thread": name,
        }))
    );
    Ok(())
}

/// Relay ids from flags, falling back to environment variables.
///
/// Environment fallback exists so a DSH turn can export its session id once and
/// not repeat it on every call.
fn relay_headers(args: &Args) -> Result<relay::RelayHeaders> {
    let pick = |flag: &str, env: &str| -> Option<String> {
        args.flag(flag)
            .map(str::to_string)
            .or_else(|| std::env::var(env).ok())
            .filter(|value| !value.trim().is_empty())
    };
    Ok(relay::RelayHeaders {
        muse_session_id: pick("muse-session", "MUSE_SESSION_ID"),
        dsh_session_id: pick("dsh-session", relay::ENV_DSH_SESSION),
        dsh_model: pick("dsh-model", relay::ENV_DSH_MODEL),
    })
}

async fn cmd_history(client: &Arc<MuseClient>, args: &Args) -> Result<()> {
    let (session_id, name) = resolve_thread(client, args).await?;
    if args.has("follow") {
        return follow_history(
            client,
            session_id.as_deref(),
            name.as_deref(),
            args,
            &mut std::io::stdout(),
        )
        .await;
    }
    let limit = args.flag_u64("limit")?.unwrap_or(40) as u32;
    let history = client.history(session_id.as_deref(), limit).await?;
    println!(
        "{}",
        cli::render(&json!({
            "thread": name,
            "session_id": session_id,
            "history": history,
        }))
    );
    Ok(())
}

/// The longest pause between history reads while no subscription is open.
const UNSUBSCRIBED_INTERVAL: Duration = Duration::from_secs(2);

/// The shortest time between history reads while subscribed. A reply can send
/// many events in a row, and each one may ask for a read.
const MIN_READ_GAP: Duration = Duration::from_secs(1);

/// The shortest time between two attempts to subscribe. An attempt can hold up
/// the history reads until it times out, and an abandoned one is not cancelled
/// on the gateway. Shorter in tests, which wait it out.
const SUBSCRIBE_RETRY: Duration = Duration::from_secs(if cfg!(test) { 3 } else { 30 });

/// Print each new history event once, as JSON Lines, until interrupted, until
/// `--count` events are out, or until `--until-idle` seconds pass without one.
///
/// `/chat/subscribe` only tells when to read history. What is printed comes from
/// history alone: a live event numbers its `seq` differently, and whether the
/// stream replays what a disconnect missed is not measured. `--interval` is the
/// longest time between two reads. It picks up what the stream did not announce,
/// and it finds a dead socket, which looks like silence on the stream.
async fn follow_history(
    client: &Arc<MuseClient>,
    session_id: Option<&str>,
    name: Option<&str>,
    args: &Args,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let interval = Duration::from_secs(args.flag_u64("interval")?.unwrap_or(10).max(1));
    let unsubscribed_interval = interval.min(UNSUBSCRIBED_INTERVAL);
    let idle_limit = args.flag_u64("until-idle")?.map(Duration::from_secs);
    let max_events = args.flag_u64("count")?;
    let mut outage_reported = false;
    let mut report_outage = |err: &anyhow::Error, is_new: bool| {
        if is_new || !outage_reported {
            eprintln!(
                "no live subscription: {err:#}; reading history about every {}s until it is back",
                unsubscribed_interval.as_secs()
            );
            outage_reported = true;
        }
    };

    // Seed the cursor with what already exists so `--follow` shows only new
    // traffic instead of replaying the whole transcript.
    let baseline = client.history(session_id, 80).await?;
    let mut last_read = std::time::Instant::now();
    let mut new_events = NewEvents::after(&baseline);
    let mut emitted = 0u64;
    let mut last_activity = last_read;

    eprintln!(
        "following {}{} from seq {} (interval {}s)",
        name.unwrap_or("primary"),
        session_id.map(|id| format!(" ({id})")).unwrap_or_default(),
        new_events.cursor,
        interval.as_secs()
    );
    // The first round subscribes. The baseline comes before it, so that a slow
    // answer cannot hide a message, and the read that follows closes the gap.
    let mut subscription = None;
    let mut subscribe_at = last_read;

    loop {
        // Nothing may announce the end of a reply once more if history lagged
        // behind the notification, so an unfinished one is read again soon.
        let longest = if subscription.is_some() && new_events.unfinished.is_empty() {
            interval
        } else {
            unsubscribed_interval
        };
        let mut pause = longest.saturating_sub(last_read.elapsed());
        if let Some(idle) = idle_limit {
            // Wake at the idle limit too, or a long `--interval` overshoots it.
            pause = pause.min(idle.saturating_sub(last_activity.elapsed()));
        }
        match &mut subscription {
            Some(open) => {
                let gap = MIN_READ_GAP.saturating_sub(last_read.elapsed());
                if let Err(err) = wait_for_news(open, pause, gap, &mut last_activity).await {
                    let now = std::time::Instant::now();
                    // A subscription that ends right after it opened is the
                    // same outage going on, not a new one.
                    report_outage(&err, now >= subscribe_at);
                    subscription = None;
                    // Let a history read come first: it dials again if the
                    // socket is dead, and the two would otherwise both do so.
                    subscribe_at = subscribe_at.max(now + unsubscribed_interval);
                    continue;
                }
            }
            None if std::time::Instant::now() < subscribe_at => tokio::time::sleep(pause).await,
            None => {
                let attempt = match idle_limit {
                    Some(idle) => {
                        let remaining = idle.saturating_sub(last_activity.elapsed());
                        if remaining.is_zero() {
                            stop_for_idle(&new_events, idle);
                            return Ok(());
                        }
                        match tokio::time::timeout(remaining, client.subscribe_chat(session_id))
                            .await
                        {
                            Ok(result) => result,
                            Err(_) => {
                                stop_for_idle(&new_events, idle);
                                return Ok(());
                            }
                        }
                    }
                    None => client.subscribe_chat(session_id).await,
                };
                subscribe_at = std::time::Instant::now() + SUBSCRIBE_RETRY;
                match attempt {
                    Ok(open) => subscription = Some(open),
                    Err(err) => {
                        report_outage(&err, false);
                        // There is no gap to close, so the next read keeps
                        // its usual distance from the last one.
                        continue;
                    }
                }
            }
        }

        let history = loop {
            match client.history(session_id, 80).await {
                Ok(history) => break history,
                Err(err) => {
                    eprintln!("history poll failed: {err}");
                    // Try again soon even with a long `--interval`: the
                    // notification behind this read does not come twice.
                    match idle_limit {
                        Some(idle) => {
                            let remaining = idle.saturating_sub(last_activity.elapsed());
                            if !remaining.is_zero() {
                                tokio::time::sleep(unsubscribed_interval.min(remaining)).await;
                            }
                            if last_activity.elapsed() >= idle {
                                stop_for_idle(&new_events, idle);
                                return Ok(());
                            }
                        }
                        None => tokio::time::sleep(unsubscribed_interval).await,
                    }
                }
            }
        };
        last_read = std::time::Instant::now();
        let (finished, changed) = new_events.read(&history, last_read);
        if changed {
            last_activity = last_read;
        }
        for event in finished {
            // JSON Lines: one event per line so the output can be piped into jq
            // without a growing array.
            writeln!(out, "{}", serde_json::to_string(&event)?)?;
            emitted += 1;
        }
        if let Some(max) = max_events {
            if emitted >= max {
                eprintln!("stopped after {emitted} events (--count)");
                return Ok(());
            }
        }
        if let Some(idle) = idle_limit {
            if last_activity.elapsed() >= idle {
                stop_for_idle(&new_events, idle);
                return Ok(());
            }
        }
    }
}

fn stop_for_idle(new_events: &NewEvents, idle: Duration) {
    if !new_events.unfinished.is_empty() {
        eprintln!(
            "a reply is not finished yet and was not printed; read it later with `muse history`"
        );
    }
    eprintln!("stopped after {}s idle", idle.as_secs());
}

/// Which history events `--follow` has not printed yet.
struct NewEvents {
    /// The highest `seq` read so far.
    cursor: u64,
    /// Replies that are still being written, as last read, and since when they
    /// have not changed. They do not hold up what follows them.
    unfinished: HashMap<u64, (Value, std::time::Instant)>,
    /// The last reply of the baseline, if its `status` does not say that it is
    /// finished. It is either an old reply or the first fragment of a new one, and
    /// only a change tells.
    undecided: Option<Value>,
}

impl NewEvents {
    fn after(baseline: &Value) -> Self {
        let events = history_events(baseline);
        Self {
            cursor: newest_seq(baseline),
            // An old streaming event in the baseline may never finish and must
            // not keep polling frequent; a latest reply that changes is caught
            // through `undecided` instead.
            unfinished: HashMap::new(),
            undecided: events
                .iter()
                .filter(|event| client::is_reply(event))
                .max_by_key(|event| event_seq(event))
                .filter(|event| !client::is_finished(event, Duration::ZERO))
                .cloned(),
        }
    }

    /// The events to print after a history read, and whether that read showed
    /// anything new, finished or not.
    fn read(&mut self, history: &Value, now: std::time::Instant) -> (Vec<Value>, bool) {
        let mut finished = Vec::new();
        let mut changed = false;
        // Rebuilt on each read: a reply that has left the window can no longer
        // be printed, and must not keep the reads frequent.
        let mut before = std::mem::take(&mut self.unfinished);
        for event in history_events(history) {
            let seq = event_seq(event);
            let previous = before.remove(&seq);
            let decided = self
                .undecided
                .take_if(|old| event_seq(old) == seq && old != event)
                .is_some();
            if seq <= self.cursor && previous.is_none() && !decided {
                continue;
            }
            self.cursor = self.cursor.max(seq);
            let unchanged_since = previous
                .filter(|(old, _)| old == event)
                .map(|(_, since)| since);
            let since = unchanged_since.unwrap_or(now);
            let is_finished = client::is_finished(event, now.duration_since(since));
            changed |= is_finished || unchanged_since.is_none();
            if is_finished {
                finished.push(event.clone());
            } else {
                self.unfinished.insert(seq, (event.clone(), since));
            }
        }
        (finished, changed)
    }
}

/// Wait up to `limit` for the subscription to announce something new, and at
/// least `gap` once it has. Signs that a reply is being written move
/// `last_activity`, or `--until-idle` would stop in the middle of a long one.
async fn wait_for_news(
    subscription: &mut transport::Subscription,
    limit: Duration,
    gap: Duration,
    last_activity: &mut std::time::Instant,
) -> Result<()> {
    let gap_over = tokio::time::Instant::now() + gap.min(limit);
    let news = async {
        loop {
            let record = subscription.next().await?;
            *last_activity = std::time::Instant::now();
            if client::may_add_history(&record) {
                break;
            }
        }
        Ok::<(), anyhow::Error>(())
    };
    if let Ok(outcome) = tokio::time::timeout(limit, news).await {
        outcome?;
    }
    tokio::time::sleep_until(gap_over).await;
    // One message announces itself several times in a row. The next history read
    // covers every record that is already here, so they must not cause more.
    while let Some(record) = subscription.next().now_or_never() {
        let _ = record?;
        *last_activity = std::time::Instant::now();
    }
    Ok(())
}

/// Highest `seq` in a history payload.
fn newest_seq(history: &Value) -> u64 {
    history_events(history)
        .iter()
        .map(event_seq)
        .max()
        .unwrap_or(0)
}

fn event_seq(event: &Value) -> u64 {
    event.get("seq").and_then(Value::as_i64).unwrap_or(0).max(0) as u64
}

/// The `chat_events` array, tolerating a wrapped payload.
fn history_events<'a>(history: &'a Value) -> &'a [Value] {
    history
        .get("chat_events")
        .and_then(Value::as_array)
        .or_else(|| history.get("result")?.get("chat_events")?.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

#[cfg(test)]
mod follow_tests {
    use super::*;
    use crate::client::tests::connected_client;
    use crate::transport::tests::{
        hand_fed, FakeGateway, DROPPED_SESSION, FAILING_HISTORY_SESSION, REFUSED_SESSION,
        STALLED_SESSION, STREAMING_SESSION,
    };

    /// Run `muse history --follow` with `flags` against a fake gateway, where one
    /// new event arrives after the baseline, and return what it printed.
    async fn follow(session_id: &str, flags: &[&str]) -> String {
        let gateway = FakeGateway::start(true).await;
        let (client, dir) = connected_client(&gateway.url).await;
        let mut raw = vec!["history".to_string(), "--follow".to_string()];
        raw.extend(flags.iter().map(|flag| flag.to_string()));
        let args = Args::parse(&raw).expect("args");
        let mut out = Vec::new();
        tokio::time::timeout(
            Duration::from_secs(10),
            follow_history(&client, Some(session_id), None, &args, &mut out),
        )
        .await
        .expect("a stop long before the interval")
        .expect("follow");
        let _ = std::fs::remove_dir_all(dir);
        String::from_utf8(out).expect("utf-8")
    }

    // Only the notification can explain a read this early: the interval is far
    // beyond the time limit in `follow`.
    #[tokio::test]
    async fn an_announced_event_is_printed_before_the_interval() {
        let text = follow("s1", &["--interval=60", "--count=1"]).await;
        assert_eq!(text, "{\"event_name\":\"message.user\",\"seq\":2}\n");
    }

    #[tokio::test]
    async fn a_refused_subscription_falls_back_to_polling() {
        let text = follow(REFUSED_SESSION, &["--interval=60", "--count=1"]).await;
        assert_eq!(text, "{\"event_name\":\"message.user\",\"seq\":2}\n");
    }

    // The fake gateway ends the first subscription, and the event arrives only
    // once a second one is open.
    #[tokio::test]
    async fn a_dropped_subscription_is_opened_again() {
        let text = follow(DROPPED_SESSION, &["--interval=60", "--count=1"]).await;
        assert_eq!(text, "{\"event_name\":\"message.user\",\"seq\":2}\n");
    }

    // The message arrives while the subscription attempt is still unanswered.
    #[tokio::test]
    async fn an_event_during_a_stalled_subscription_is_printed() {
        let text = follow(STALLED_SESSION, &["--interval=60", "--count=1"]).await;
        assert_eq!(text, "{\"event_name\":\"message.user\",\"seq\":2}\n");
    }

    // History holds the reply first unfinished and then finished, both times
    // under the same `seq`. Only the unfinished one is announced.
    #[tokio::test]
    async fn a_reply_is_printed_once_it_is_finished() {
        let text = follow(STREAMING_SESSION, &["--interval=60", "--count=1"]).await;
        assert_eq!(
            text,
            "{\"event_name\":\"message.assistant\",\"seq\":2,\"status\":\"completed\"}\n"
        );
    }

    fn history_of(events: &[Value]) -> Value {
        json!({ "chat_events": events })
    }

    /// A reply without a `status`.
    fn bare_reply(seq: u64, text: &str) -> Value {
        json!({ "event_name": "message.assistant", "seq": seq, "display_text": text })
    }

    #[test]
    fn a_fragment_in_the_baseline_is_printed_once_it_is_finished() {
        let now = std::time::Instant::now();
        let mut new_events = NewEvents::after(&history_of(&[bare_reply(1, "a")]));
        let mut reply = bare_reply(1, "a b");
        reply["status"] = json!("completed");
        let history = history_of(&[reply.clone()]);
        assert_eq!(new_events.read(&history, now).0, [reply]);
        assert!(new_events.read(&history, now).0.is_empty());
    }

    #[test]
    fn an_old_reply_without_a_status_is_not_printed() {
        let now = std::time::Instant::now();
        let history = history_of(&[bare_reply(1, "a"), bare_reply(2, "b")]);
        let mut new_events = NewEvents::after(&history);
        let later = now + Duration::from_secs(60);
        assert_eq!(new_events.read(&history, later), (Vec::new(), false));
        assert!(new_events.unfinished.is_empty());
    }

    #[test]
    fn an_old_streaming_reply_does_not_keep_reading_fast_or_warn() {
        let streaming = json!({
            "event_name": "message.assistant",
            "seq": 1,
            "status": "streaming",
        });
        let history = history_of(&[streaming]);
        let mut new_events = NewEvents::after(&history);
        assert!(new_events.unfinished.is_empty());
        let later = std::time::Instant::now() + Duration::from_secs(60);
        assert_eq!(new_events.read(&history, later), (Vec::new(), false));
        assert!(new_events.unfinished.is_empty());
    }

    #[test]
    fn a_baseline_reply_that_finishes_is_printed() {
        let streaming = json!({
            "event_name": "message.assistant",
            "seq": 1,
            "status": "streaming",
        });
        let history = history_of(&[streaming]);
        let mut new_events = NewEvents::after(&history);
        let completed = json!({
            "event_name": "message.assistant",
            "seq": 1,
            "status": "completed",
        });
        let done = history_of(&[completed.clone()]);
        assert_eq!(
            new_events.read(&done, std::time::Instant::now()).0,
            [completed]
        );
    }

    fn after(start: std::time::Instant, seconds: u64) -> std::time::Instant {
        start + Duration::from_secs(seconds)
    }

    // The quiet time counts from the last change, not from the first read.
    #[test]
    fn a_new_reply_without_a_status_is_printed_after_a_quiet_time() {
        let start = std::time::Instant::now();
        let mut new_events = NewEvents::after(&history_of(&[]));
        let whole = history_of(&[bare_reply(1, "a b")]);
        let fragment = history_of(&[bare_reply(1, "a")]);
        assert_eq!(
            new_events.read(&fragment, after(start, 0)),
            (Vec::new(), true)
        );
        assert_eq!(
            new_events.read(&fragment, after(start, 2)),
            (Vec::new(), false)
        );
        assert_eq!(new_events.read(&whole, after(start, 4)), (Vec::new(), true));
        assert_eq!(
            new_events.read(&whole, after(start, 6)),
            (Vec::new(), false)
        );
        assert_eq!(
            new_events.read(&whole, after(start, 9)).0,
            [bare_reply(1, "a b")]
        );
    }

    #[tokio::test]
    async fn a_burst_of_events_causes_one_read() {
        let (feed, mut subscription) = hand_fed();
        let record = "{\"event\":\"delta.other\"}\n";
        feed(record, false);
        let burst = async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            feed(record, false);
        };
        let (limit, gap) = (Duration::from_secs(5), Duration::from_millis(200));
        let mut last_activity = std::time::Instant::now();
        let (waited, ()) = tokio::join!(
            wait_for_news(&mut subscription, limit, gap, &mut last_activity),
            burst
        );
        waited.expect("news");
        assert!(subscription.next().now_or_never().is_none());
    }

    #[tokio::test]
    async fn a_reply_being_written_is_activity() {
        let (feed, mut subscription) = hand_fed();
        feed("{\"event\":\"delta.text_append\"}\n", false);
        let before = std::time::Instant::now();
        let mut last_activity = before;
        let limit = Duration::from_millis(50);
        wait_for_news(&mut subscription, limit, Duration::ZERO, &mut last_activity)
            .await
            .expect("an open subscription");
        assert!(last_activity > before);
    }

    #[tokio::test]
    async fn a_live_notification_is_activity() {
        let (feed, mut subscription) = hand_fed();
        feed("{\"event\":\"message.user\"}\n", false);
        let before = std::time::Instant::now();
        let mut last_activity = before;
        wait_for_news(
            &mut subscription,
            Duration::from_millis(50),
            Duration::ZERO,
            &mut last_activity,
        )
        .await
        .expect("an open subscription");
        assert!(last_activity > before);
    }

    #[tokio::test]
    async fn the_idle_limit_does_not_wait_for_the_interval() {
        let started = std::time::Instant::now();
        let text = follow("s1", &["--interval=60", "--until-idle=1"]).await;
        assert_eq!(text.lines().count(), 1, "{text}");
        // The event arrives after 300 ms and starts the idle time again.
        assert!(started.elapsed() >= Duration::from_millis(1300));
    }

    #[tokio::test]
    async fn a_stalled_subscription_does_not_hold_the_idle_limit() {
        let started = std::time::Instant::now();
        let text = follow(STALLED_SESSION, &["--interval=60", "--until-idle=1"]).await;
        assert!(text.is_empty(), "{text}");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "took {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn a_failing_history_poll_still_stops_at_the_idle_limit() {
        let started = std::time::Instant::now();
        let text = follow(
            FAILING_HISTORY_SESSION,
            &["--interval=60", "--until-idle=1"],
        )
        .await;
        assert!(text.is_empty(), "{text}");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "took {:?}",
            started.elapsed()
        );
    }
}

async fn cmd_cancel(client: &Arc<MuseClient>, args: &Args) -> Result<()> {
    let session_id = match args.positional_opt(1) {
        Some(id) => id,
        None => resolve_thread(client, args)
            .await?
            .0
            .ok_or_else(|| anyhow!("muse cancel needs a session id or --thread NAME"))?,
    };
    println!("{}", cli::render(&client.cancel_stream(&session_id).await?));
    Ok(())
}

async fn cmd_fs(client: &Arc<MuseClient>, args: &Args) -> Result<()> {
    let action = args.positional(1, "action")?;
    match action.as_str() {
        "ls" | "list" => {
            let path = args.positional_opt(2).unwrap_or_default();
            println!("{}", cli::render(&client.fs_list(&path).await?));
        }
        "stat" => {
            println!(
                "{}",
                cli::render(&client.fs_stat(&args.positional(2, "path")?).await?)
            );
        }
        "cat" | "read" => {
            let path = args.positional(2, "path")?;
            let offset = args.flag_u64("offset")?.unwrap_or(0);
            let len = args.flag_u64("len")?.unwrap_or(262_144) as usize;
            let (bytes, text) = client.fs_read_window(&path, offset, len).await?;
            if args.has("base64") || text.is_none() {
                // The server only decodes to `text` when the window lands on a
                // UTF-8 boundary; a mid-character offset comes back as raw
                // bytes. Say so instead of silently returning base64.
                let reason = if args.has("base64") {
                    "requested"
                } else {
                    "window is not on a UTF-8 character boundary; shift --offset"
                };
                println!(
                    "{}",
                    cli::render(&json!({
                        "path": path,
                        "offset": offset,
                        "bytes": bytes.len(),
                        "encoding": "base64",
                        "why_base64": reason,
                        "content": client::base64_encode(&bytes),
                    }))
                );
            } else {
                println!(
                    "{}",
                    cli::render(&json!({
                        "path": path,
                        "offset": offset,
                        "bytes": bytes.len(),
                        "encoding": "utf8",
                        "content": text.unwrap_or_default(),
                    }))
                );
            }
        }
        "get" | "download" => {
            let remote = args.positional(2, "remote path")?;
            let local = PathBuf::from(args.positional(3, "local path")?);
            let bytes = client.fs_download(&remote).await?;
            if let Some(parent) = local.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)?;
                }
            }
            std::fs::write(&local, &bytes)
                .map_err(|err| exit::local(format!("cannot write {}: {err}", local.display())))?;
            println!(
                "{}",
                cli::render(&json!({
                    "remote": remote,
                    "local": local.display().to_string(),
                    "bytes": bytes.len(),
                }))
            );
        }
        "put" | "upload" => {
            let local = PathBuf::from(args.positional(2, "local path")?);
            let remote = args.positional(3, "remote path")?;
            println!("{}", cli::render(&client.fs_upload(&local, &remote).await?));
        }
        "mkdir" => {
            let path = args.positional(2, "path")?;
            println!(
                "{}",
                cli::render(&client.fs_mkdir(&path, args.has("recursive")).await?)
            );
        }
        "mv" | "rename" => {
            let from = args.positional(2, "from")?;
            let to = args.positional(3, "to")?;
            println!("{}", cli::render(&client.fs_rename(&from, &to).await?));
        }
        "rm" | "delete" => {
            if !args.has("confirm") {
                bail!("deleting workspace files is irreversible; add --confirm");
            }
            let path = args.positional(2, "path")?;
            println!(
                "{}",
                cli::render(&client.fs_delete(&path, args.has("recursive")).await?)
            );
        }
        "search" | "find" => {
            let query = args.positional_opt(2).unwrap_or_default();
            let extensions: Vec<String> = args
                .flag("ext")
                .map(|raw| {
                    raw.split(',')
                        .map(|part| part.trim().trim_start_matches('.').to_string())
                        .filter(|part| !part.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            println!(
                "{}",
                cli::render(&client.fs_search(&query, &extensions).await?)
            );
        }
        "library" => {
            let preset = args.flag("preset").unwrap_or("recents");
            println!("{}", cli::render(&client.fs_library(preset).await?));
        }
        other => bail!(
            "unknown fs action `{other}`; \
             expected ls|stat|cat|get|put|mkdir|mv|rm|search|library"
        ),
    }
    Ok(())
}

async fn cmd_goals(client: &Arc<MuseClient>, args: &Args) -> Result<()> {
    let action = args.positional(1, "action")?;
    match action.as_str() {
        "list" => {
            let mut path = "/api/goals".to_string();
            if args.has("all") {
                path.push_str("?include_archived=true");
            }
            println!(
                "{}",
                cli::render(&client.raw_rpc("GET", &path, None).await?)
            );
        }
        "get" => {
            let id = args.positional(2, "goal_id")?;
            println!(
                "{}",
                cli::render(
                    &client
                        .raw_rpc("GET", &format!("/api/goals/{id}"), None)
                        .await?
                )
            );
        }
        "create" => {
            let body = json!({
                "title": args.flag("title").ok_or_else(|| anyhow!("--title is required"))?,
                "summary": args.flag("summary").ok_or_else(|| anyhow!("--summary is required"))?,
                "description": args.flag("description").ok_or_else(|| anyhow!("--description is required"))?,
                "emoji": args.flag("emoji").unwrap_or("🎯"),
            });
            println!(
                "{}",
                cli::render(&client.raw_rpc("POST", "/api/goals", Some(body)).await?)
            );
        }
        "update" => {
            let id = args.positional(2, "goal_id")?;
            let mut body = serde_json::Map::new();
            for key in [
                "title",
                "summary",
                "description",
                "status",
                "emoji",
                "momentum",
            ] {
                if let Some(value) = args.flag(key) {
                    body.insert(key.to_string(), json!(value));
                }
            }
            if body.is_empty() {
                bail!("give at least one of --title --summary --description --status --emoji --momentum");
            }
            println!(
                "{}",
                cli::render(
                    &client
                        .raw_rpc(
                            "PATCH",
                            &format!("/api/goals/{id}"),
                            Some(Value::Object(body))
                        )
                        .await?
                )
            );
        }
        "delete" => {
            if !args.has("confirm") {
                bail!("deleting a goal is irreversible; add --confirm");
            }
            let id = args.positional(2, "goal_id")?;
            println!(
                "{}",
                cli::render(
                    &client
                        .raw_rpc("DELETE", &format!("/api/goals/{id}"), None)
                        .await?
                )
            );
        }
        other => bail!("unknown goals action `{other}`; expected list|get|create|update|delete"),
    }
    Ok(())
}

async fn cmd_settings(client: &Arc<MuseClient>, args: &Args) -> Result<()> {
    let action = args.positional_opt(1).unwrap_or_else(|| "read".to_string());
    match action.as_str() {
        "read" => {
            let mut out = serde_json::Map::new();
            for (key, path) in [
                ("model", "/model"),
                ("identity", "/api/identity"),
                ("tab_order", "/api/navigation/tab-order"),
                ("product_improvements", "/api/product-improvements"),
                ("voice_active", "/api/voice/active-voice"),
                ("chat_themes", "/api/chat/themes"),
                ("onboarding_tasks", "/api/onboarding/tasks"),
                ("onboarding_variants", "/api/onboarding/variants"),
            ] {
                match client.raw_rpc("GET", path, None).await {
                    Ok(value) => {
                        out.insert(key.to_string(), value);
                    }
                    Err(err) => {
                        out.insert(key.to_string(), json!({ "error": err.to_string() }));
                    }
                }
            }
            println!("{}", cli::render(&Value::Object(out)));
        }
        "set-voice" => {
            let voice = args.positional(2, "voice-id")?;
            println!(
                "{}",
                cli::render(
                    &client
                        .raw_rpc(
                            "POST",
                            "/api/voice/active-voice",
                            Some(json!({ "voice_id": voice })),
                        )
                        .await?
                )
            );
        }
        "set-tab-order" => {
            let order: Vec<String> = args.positionals.iter().skip(2).cloned().collect();
            if order.is_empty() {
                bail!("muse settings set-tab-order <tab>...");
            }
            println!(
                "{}",
                cli::render(
                    &client
                        .raw_rpc(
                            "POST",
                            "/api/navigation/tab-order",
                            Some(json!({ "tab_order": order })),
                        )
                        .await?
                )
            );
        }
        other => bail!("unknown settings action `{other}`; expected read|set-voice|set-tab-order"),
    }
    Ok(())
}

/// Build the request body from `--set key=value`, `--body`, or `--json-file`.
///
/// `--set` exists because Windows PowerShell 5.1 strips double quotes even
/// inside single quotes before handing the string to a native process:
///
/// ```text
/// '{"method":"/x"}'  ->  {method:/x}      (quotes gone, JSON invalid)
/// ```
///
/// `--set` carries no quoting characters at all, so it survives every shell.
fn json_argument(args: &Args) -> Result<Option<Value>> {
    let sets = args.flag_all("set");
    if args.has("set") && sets.is_empty() {
        bail!("--set expects key=value");
    }
    if args.has("body") && args.flag("body").is_none() {
        bail!("--body requires a JSON value (or `-` to read stdin)");
    }
    if args.has("json-file") && args.flag("json-file").is_none() {
        bail!("--json-file requires a path");
    }
    if args.flag("body").is_some() && args.flag("json-file").is_some() {
        bail!("use either --body or --json-file, not both");
    }
    if !sets.is_empty() {
        let mut map = serde_json::Map::new();
        for entry in sets {
            let (key, raw) = entry
                .split_once('=')
                .ok_or_else(|| anyhow!("--set expects key=value, got `{entry}`"))?;
            let key = key.trim();
            if key.is_empty() {
                bail!("--set needs a key before `=`: `{entry}`");
            }
            map.insert(key.to_string(), parse_scalar(raw.trim()));
        }
        if args.flag("body").is_some() || args.flag("json-file").is_some() {
            bail!("use either --set or --body/--json-file, not both");
        }
        return Ok(Some(Value::Object(map)));
    }

    if let Some(inline) = args.flag("body") {
        if inline == "-" {
            use std::io::Read;
            let mut buffer = String::new();
            std::io::stdin().read_to_string(&mut buffer)?;
            if buffer.trim().is_empty() {
                return Ok(None);
            }
            return Ok(Some(
                serde_json::from_str(&buffer).context("stdin is not valid JSON")?,
            ));
        }
        return Ok(Some(serde_json::from_str(inline).context(
            "--body is not valid JSON (Windows PowerShell strips quotes; use --set key=value \
             or --json-file instead)",
        )?));
    }
    if let Some(path) = args.flag("json-file") {
        let raw = std::fs::read_to_string(path)
            .map_err(|err| exit::local(format!("cannot read {path}: {err}")))?;
        return Ok(Some(
            serde_json::from_str(&raw).context("file does not contain valid JSON")?,
        ));
    }
    Ok(None)
}

/// Interpret a `--set` value: bare `true`/`false`/`null`, integers, and
/// comma-separated lists become typed JSON; everything else stays a string.
fn parse_scalar(raw: &str) -> Value {
    match raw {
        "true" => return Value::Bool(true),
        "false" => return Value::Bool(false),
        "null" => return Value::Null,
        _ => {}
    }
    if let Ok(number) = raw.parse::<i64>() {
        return json!(number);
    }
    // `a,b,c` becomes an array so filters and id lists work without quoting.
    if raw.contains(',') {
        return Value::Array(raw.split(',').map(|part| json!(part.trim())).collect());
    }
    json!(raw)
}

async fn cmd_rpc(client: &Arc<MuseClient>, args: &Args) -> Result<()> {
    let method = args.positional(1, "METHOD")?;
    let path = args.positional(2, "path")?;
    let params = json_argument(args)?;
    let destructive = matches!(method.to_ascii_uppercase().as_str(), "DELETE" | "PUT")
        || path.contains("/delete")
        || path.contains("/remove");
    if destructive && !args.has("confirm") {
        bail!("{method} {path} can destroy data; add --confirm");
    }
    println!(
        "{}",
        cli::render(&client.raw_rpc(&method, &path, params).await?)
    );
    Ok(())
}

/// Fetch any gateway path that answers with bytes and write it to a file.
///
/// Most routes answer JSON; this exists for `/fs/export` (a zip of the
/// requested paths), media handles, and anything else whose body is not JSON.
async fn cmd_raw(client: &Arc<MuseClient>, args: &Args) -> Result<()> {
    let path = args.positional(1, "path")?;
    let method = args.flag("method").unwrap_or("GET").to_ascii_uppercase();
    let params = json_argument(args)?;
    let out = args
        .flag("out")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("raw.bin"));

    let timeout = Duration::from_secs(args.flag_u64("timeout")?.unwrap_or(600).max(10));
    let bytes = client.raw_bytes(&method, &path, params, timeout).await?;
    if let Some(parent) = out.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::write(&out, &bytes)
        .map_err(|err| exit::local(format!("cannot write {}: {err}", out.display())))?;

    // Report the content type we can infer rather than pretending to know what
    // the server meant it to be.
    let kind = if bytes.starts_with(b"PK\x03\x04") {
        "zip"
    } else if bytes.starts_with(b"%PDF") {
        "pdf"
    } else if bytes.starts_with(b"\x89PNG") {
        "png"
    } else if bytes.starts_with(b"\xff\xd8") {
        "jpeg"
    } else if bytes
        .iter()
        .take(64)
        .all(|b| b.is_ascii_graphic() || *b == b'\n' || *b == b'\r')
    {
        "text"
    } else {
        "unknown"
    };

    println!(
        "{}",
        cli::render(&json!({
            "method": method,
            "path": path,
            "out": out.display().to_string(),
            "bytes": bytes.len(),
            "detected": kind,
        }))
    );
    Ok(())
}

/// List or decide the agent approvals that gate tool execution.
async fn cmd_approvals(client: &Arc<MuseClient>, args: &Args) -> Result<()> {
    let action = args.positional_opt(1).unwrap_or_else(|| "list".to_string());
    match action.as_str() {
        "list" => {
            reject_selection_flags(args, "list")?;
            let snapshot = client.approvals().await?;
            let verbose = args.has("verbose");
            let pending_only = args.has("pending-only");
            let mut pending = snapshot
                .get("pending")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut recent = snapshot
                .get("recent")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if pending_only {
                recent.clear();
            }
            // Compact unless the caller asked for the whole object: a list
            // answer exists to be read, and the full objects were 156 KB for
            // ten entries.
            if !verbose {
                pending = pending.iter().map(compact_approval).collect();
                recent = recent.iter().map(compact_approval).collect();
            }
            if args.has("json") {
                // Start from the gateway's own envelope and replace the two
                // lists: rebuilding from four keys silently dropped every other
                // top-level field, including the `pending_approvals` alias that
                // `show` and the MCP tool read.
                let mut payload = snapshot.clone();
                if let Some(object) = payload.as_object_mut() {
                    // The gateway also sends `pending_approvals` and
                    // `recent_approvals` as aliases of the same lists. Leaving
                    // them uncompacted would ship the full objects in the same
                    // payload whose other copy was reduced.
                    for alias in ["pending_approvals", "pending"] {
                        if object.contains_key(alias) {
                            object.insert(alias.to_string(), Value::Array(pending.clone()));
                        }
                    }
                    for alias in ["recent_approvals", "recent"] {
                        if object.contains_key(alias) {
                            object.insert(alias.to_string(), Value::Array(recent.clone()));
                        }
                    }
                    object.insert("pending_count".to_string(), json!(pending.len()));
                    object.insert("compact".to_string(), json!(!verbose));
                }
                println!("{}", cli::render(&payload));
                return Ok(());
            }
            if pending.is_empty() && recent.is_empty() {
                println!("no approvals");
                return Ok(());
            }
            for entry in &pending {
                println!("{}", approval_line(entry, "pending"));
            }
            for entry in recent.iter().take(20) {
                println!("{}", approval_line(entry, "recent"));
            }
            Ok(())
        }
        "show" => {
            reject_selection_flags(args, "show")?;
            let approval_id = args
                .positional_opt(2)
                .ok_or_else(|| anyhow!("muse approvals show needs an approval id"))?;
            let snapshot = client.approvals().await?;
            let found = find_approval(&snapshot, &approval_id)
                .ok_or_else(|| anyhow!("no approval with id {approval_id}"))?;
            println!("{}", cli::render(&found));
            Ok(())
        }
        "decide" => {
            // Two ways in: name the ids, or name a subset of the pending queue
            // by policy_subject. Both end in ONE /approvals/batch-decide, since
            // a per-id round trip is what timed out at 45 s.
            let ids: Vec<String> = args.positionals.iter().skip(2).cloned().collect();
            // `--subject` alone also means the bulk selection: naming a subset
            // is the same act whether or not `--all` is typed with it.
            let bulk = args.has("all") || !args.flag_all("subject").is_empty();
            if bulk {
                return bulk_decide(client, args, &ids).await;
            }
            if ids.len() < 2 {
                bail!(
                    "muse approvals decide needs <id>... <decision>, or --all [--subject S] <decision>"
                );
            }
            let (decision, ids) = (ids.last().cloned().unwrap(), &ids[..ids.len() - 1]);
            validate_decision(&decision)?;
            // Named ids are an explicit, countable selection, so only the
            // standing-access rule applies here.
            if !is_passive_decision(&decision) && !args.has("confirm") {
                bail!(
                    "{decision} grants access beyond the one request that is waiting; pass \
                     --confirm. Use allow_once for a single request."
                );
            }
            let decisions: Vec<Value> = ids
                .iter()
                .map(|id| json!({ "approval_id": id, "decision": decision }))
                .collect();
            let result = client.decide_approvals(Value::Array(decisions)).await?;
            let summary = decide_summary(&result);
            println!("{}", cli::render(&summary));
            ensure_all_decided(&summary)
        }
        other => bail!("unknown approvals action {other}; expected list/show/decide"),
    }
}

/// Fields a caller needs to judge an approval, in the order they matter.
///
/// `action="list"` used to return the whole approval object. Ten of those came
/// to 156 KB in one measured payload, dominated by `runtime_request_trace`,
/// `resume_token`, and `caller_wait_history` — none of which decide anything.
/// The full object stays available through `show`.
pub(crate) const APPROVAL_FIELDS: [&str; 14] = [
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

/// Reduce one approval to the decision-relevant fields that are actually present.
///
/// Absent fields are omitted rather than emitted as null: a null reads as "the
/// gateway said null", which is a different claim from "this approval has no
/// host", and the difference matters when the caller is deciding what to allow.
pub(crate) fn compact_approval(entry: &Value) -> Value {
    let mut out = serde_json::Map::new();
    for name in APPROVAL_FIELDS {
        if let Some(value) = entry.get(name) {
            out.insert(name.to_string(), value.clone());
        }
    }
    Value::Object(out)
}

#[cfg(test)]
mod bulk_tests {
    use super::*;

    fn entry(id: &str, subject: &str) -> Value {
        json!({ "approval_id": id, "status": "pending", "policy_subject": subject })
    }

    #[test]
    fn everything_is_selected_when_no_subject_is_named() {
        let snapshot = json!({
            "pending": [entry("a", "tool.hooks"), entry("b", "runtime.detached_exec")]
        });
        let targets = select_pending(&snapshot, &[]);
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].approval_id, "a");
    }

    // A filter must not widen: naming one subject and getting the rest decided
    // is the failure this feature has to make impossible.
    #[test]
    fn a_subject_filter_selects_only_that_subject() {
        let snapshot = json!({
            "pending": [
                entry("a", "tool.hooks"),
                entry("b", "runtime.detached_exec"),
                entry("c", "tool.hooks"),
            ]
        });
        let targets = select_pending(&snapshot, &["tool.hooks".to_string()]);
        assert_eq!(
            targets
                .iter()
                .map(|t| t.approval_id.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "c"]
        );
    }

    #[test]
    fn several_subjects_select_the_union() {
        let snapshot = json!({
            "pending": [entry("a", "tool.hooks"), entry("b", "other"), entry("c", "tool.exec")]
        });
        let targets = select_pending(
            &snapshot,
            &["tool.hooks".to_string(), "tool.exec".to_string()],
        );
        assert_eq!(targets.len(), 2);
    }

    #[test]
    fn the_alias_key_is_read_when_pending_is_absent() {
        let snapshot = json!({ "pending_approvals": [entry("a", "tool.hooks")] });
        assert_eq!(select_pending(&snapshot, &[]).len(), 1);
    }

    #[test]
    fn entries_without_an_id_are_skipped_rather_than_decided_blindly() {
        let snapshot = json!({
            "pending": [json!({"policy_subject": "tool.hooks"}), entry("b", "tool.hooks")]
        });
        let targets = select_pending(&snapshot, &[]);
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].approval_id, "b");
    }

    #[test]
    fn the_breakdown_counts_by_subject() {
        let targets = select_pending(
            &json!({"pending": [
                entry("a", "tool.hooks"),
                entry("b", "tool.hooks"),
                entry("c", "release"),
                json!({"approval_id": "d"}),
            ]}),
            &[],
        );
        let breakdown = bulk_breakdown(&targets);
        assert_eq!(breakdown["tool.hooks"], 2);
        assert_eq!(breakdown["release"], 1);
        assert_eq!(breakdown["(none)"], 1);
    }

    // `decided` used to count rows, so a batch where every entry failed still
    // reported a positive number and read as success.
    #[test]
    fn decided_counts_successes_not_attempts() {
        let result = json!({
            "results": [
                {"approval_id": "a", "success": true},
                {"approval_id": "b", "success": false, "error": {"code": "not_found"}},
                {"approval_id": "c", "success": false, "error": {"code": "not_found"}},
            ]
        });
        let summary = decide_summary(&result);
        assert_eq!(summary["attempted"], 3);
        assert_eq!(summary["decided"], 1);
        assert_eq!(summary["failed"], 2);
    }

    // `--all` on a read subcommand used to be accepted and ignored, which reads
    // as "list everything" when it means nothing.
    #[test]
    fn selection_flags_are_refused_on_a_read() {
        for (argv, expect_error) in [
            (vec!["approvals", "list"], false),
            (vec!["approvals", "list", "--all"], true),
            (vec!["approvals", "list", "--subject", "tool.hooks"], true),
            (vec!["approvals", "list", "--dry-run"], true),
            (vec!["approvals", "list", "--pending-only"], false),
            (vec!["approvals", "list", "--verbose"], false),
        ] {
            let raw: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
            let args = Args::parse(&raw).expect("parse");
            let refused = reject_selection_flags(&args, "list").is_err();
            assert_eq!(refused, expect_error, "argv {argv:?}");
        }
    }

    #[test]
    fn the_decisions_array_carries_one_row_per_target() {
        let targets = select_pending(&json!({"pending": [entry("a", "x"), entry("b", "y")]}), &[]);
        let decisions = bulk_decisions(&targets, "allow_once");
        let rows = decisions.as_array().expect("array");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["approval_id"], "a");
        assert_eq!(rows[0]["decision"], "allow_once");
    }
}

/// Refuse the bulk-selection flags where they cannot mean anything.
///
/// Accepting `--all` on `list` and doing nothing with it is the kind of silent
/// no-op that makes a flag look implemented when it is not.
fn reject_selection_flags(args: &Args, action: &str) -> Result<()> {
    let mut mentioned: Vec<String> = Vec::new();
    if args.has("all") {
        mentioned.push("--all".to_string());
    }
    if !args.flag_all("subject").is_empty() {
        mentioned.push("--subject".to_string());
    }
    if args.has("dry-run") {
        mentioned.push("--dry-run".to_string());
    }
    if mentioned.is_empty() {
        return Ok(());
    }
    bail!(
        "{} {} only for `decide`, not `{action}`; `{action}` is already a read",
        mentioned.join(" / "),
        if mentioned.len() == 1 {
            "applies"
        } else {
            "apply"
        }
    );
}

/// Whether this run may send decisions without `--confirm`.
///
/// Two separate questions, because "passive" bounds how long a grant lasts and
/// says nothing about how many decisions nobody read:
///
/// - a non-passive decision always needs `--confirm`, whatever the selection;
/// - a selection with no `--subject` filter needs `--confirm` even for a
///   passive one. Sweeping the whole queue is the one shape where a single flag
///   can approve twenty-odd unseen requests, and the queue exists so somebody
///   looks at it.
///
/// A `--subject` names what is being granted, so `allow_once` there stays
/// unconfirmed: that is a reviewable, bounded act rather than a sweep.
pub(crate) fn bulk_needs_confirm(decision: &str, subjects: &[String]) -> bool {
    !is_passive_decision(decision) || subjects.is_empty()
}

/// The confirm gate, shared by the id path and the bulk path.
pub(crate) fn validate_confirm(args: &Args, decision: &str, subjects: &[String]) -> Result<()> {
    if !bulk_needs_confirm(decision, subjects) || args.has("confirm") {
        return Ok(());
    }
    if is_passive_decision(decision) {
        bail!(
            "deciding the whole pending queue needs --confirm even for {decision}, because \
             it applies to every waiting request at once. Narrow it with --subject, or pass \
             --confirm to approve them all."
        );
    }
    bail!(
        "{decision} grants access beyond the one request that is waiting; pass --confirm. \
         Use allow_once for a single request."
    );
}

/// Apply one decision to every selected pending approval.
///
/// `--dry-run` answers the same shape without sending anything, because the
/// selection is the part a caller cannot check by reading a single id.
async fn bulk_decide(client: &Arc<MuseClient>, args: &Args, rest: &[String]) -> Result<()> {
    let decision = rest
        .last()
        .cloned()
        .ok_or_else(|| anyhow!("muse approvals decide --all needs a decision"))?;
    validate_decision(&decision)?;
    let subjects = args.flag_all("subject");
    validate_confirm(args, &decision, &subjects)?;

    let snapshot = client.approvals().await?;
    let targets = select_pending(&snapshot, &subjects);
    let dry_run = args.has("dry-run");
    let breakdown = bulk_breakdown(&targets);
    let unusable = count_unusable_pending(&snapshot);

    if targets.is_empty() {
        println!(
            "{}",
            cli::render(&json!({
                "selected": 0,
                "decision": decision,
                "subjects": subjects,
                "by_policy_subject": breakdown,
                "attempted": 0,
                "decided": 0,
                "failed": 0,
                "unusable": unusable,
                "dry_run": dry_run,
                "note": if unusable > 0 {
                    "no selectable pending approval matched; some entries carry no approval_id"
                } else {
                    "no pending approval matched the selection"
                },
            }))
        );
        return Ok(());
    }

    if dry_run {
        let ids: Vec<&str> = targets.iter().map(|t| t.approval_id.as_str()).collect();
        println!(
            "{}",
            cli::render(&json!({
                "selected": targets.len(),
                "decision": decision,
                "subjects": subjects,
                "by_policy_subject": breakdown,
                "approval_ids": ids,
                "attempted": 0,
                "decided": 0,
                "failed": 0,
                "unusable": unusable,
                "dry_run": true,
            }))
        );
        return Ok(());
    }

    let result = client
        .decide_approvals(bulk_decisions(&targets, &decision))
        .await?;
    let mut summary = decide_summary(&result);
    if let Some(object) = summary.as_object_mut() {
        object.insert("selected".to_string(), json!(targets.len()));
        object.insert("subjects".to_string(), json!(subjects));
        object.insert("by_policy_subject".to_string(), breakdown);
        object.insert("unusable".to_string(), json!(unusable));
        object.insert("dry_run".to_string(), json!(false));
    }
    println!("{}", cli::render(&summary));
    ensure_all_decided(&summary)
}

/// One pending approval, reduced to what a bulk decision needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BulkTarget {
    pub approval_id: String,
    pub policy_subject: String,
}

/// Select the pending approvals a bulk decision applies to.
///
/// `subjects` empty means every pending approval. Selection is deliberate: a
/// bulk approve that silently widened to something the caller did not name
/// would grant access nobody asked for, so the filter is applied on the value
/// the gateway actually recorded rather than on anything inferred.
pub(crate) fn count_unusable_pending(snapshot: &Value) -> usize {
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

pub(crate) fn select_pending(snapshot: &Value, subjects: &[String]) -> Vec<BulkTarget> {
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

/// Count the selected targets by `policy_subject`, so a caller can see exactly
/// what a bulk decision is about to touch before it is sent.
pub(crate) fn bulk_breakdown(targets: &[BulkTarget]) -> Value {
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

/// Build the `decisions` array for one bulk decision.
pub(crate) fn bulk_decisions(targets: &[BulkTarget], decision: &str) -> Value {
    Value::Array(
        targets
            .iter()
            .map(|target| json!({ "approval_id": target.approval_id, "decision": decision }))
            .collect(),
    )
}

/// Decisions that only affect the request already waiting.
pub(crate) fn is_passive_decision(decision: &str) -> bool {
    matches!(decision, "allow_once" | "deny")
}

pub(crate) const DECISIONS: [&str; 7] = [
    "allow_once",
    "allow_session",
    "allow_today",
    "allow_always",
    "auto_allow",
    "deny",
    "deny_always",
];

fn validate_decision(decision: &str) -> Result<()> {
    if DECISIONS.contains(&decision) {
        return Ok(());
    }
    bail!(
        "unknown decision `{decision}`; expected one of {}",
        DECISIONS.join(", ")
    )
}

/// One line per approval: id, status, host or path, and why it was raised.
fn approval_line(entry: &Value, tag: &str) -> String {
    let id = entry
        .get("approval_id")
        .and_then(Value::as_str)
        .unwrap_or("-");
    let status = entry.get("status").and_then(Value::as_str).unwrap_or("-");
    let reason = entry
        .get("decision_reason")
        .and_then(Value::as_str)
        .or_else(|| entry.get("reason").and_then(Value::as_str))
        .unwrap_or("");
    let target = entry
        .get("host")
        .and_then(Value::as_str)
        .map(|host| {
            let method = entry.get("method").and_then(Value::as_str).unwrap_or("");
            let path = entry.get("path").and_then(Value::as_str).unwrap_or("");
            format!("{method} {host}{path}")
        })
        .or_else(|| {
            entry
                .get("binary_path")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_default();
    format!("{tag:<7} {id} {status:<10} {target} {reason}")
}

fn find_approval(snapshot: &Value, approval_id: &str) -> Option<Value> {
    for key in ["pending", "pending_approvals", "recent"] {
        let Some(list) = snapshot.get(key).and_then(Value::as_array) else {
            continue;
        };
        if let Some(found) = list
            .iter()
            .find(|entry| entry.get("approval_id").and_then(Value::as_str) == Some(approval_id))
        {
            return Some(found.clone());
        }
    }
    None
}

pub(crate) fn decide_summary(result: &Value) -> Value {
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

/// A batch with any failed row is a partial outcome, not success.
///
/// The JSON summary is already on stdout; the exit status is what a script
/// reads, and re-running would re-apply the rows that did succeed.
fn ensure_all_decided(summary: &Value) -> Result<()> {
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

/// Call a route on a specific gateway service (`muse rpc` always uses the
/// daemon).
async fn cmd_service(client: &Arc<MuseClient>, args: &Args) -> Result<()> {
    let service = args.positional(1, "SERVICE")?;
    let service: u64 = service
        .parse()
        .map_err(|_| anyhow!("SERVICE must be a number; got {service}"))?;
    let method = args.positional(2, "METHOD")?.to_ascii_uppercase();
    let path = args.positional(3, "path")?;
    let params = json_argument(args)?;
    let value = client.raw_rpc_on(&method, &path, params, service).await?;
    println!("{}", cli::render(&value));
    Ok(())
}

async fn cmd_web(client: &Arc<MuseClient>, args: &Args) -> Result<()> {
    let method = args.positional(1, "METHOD")?;
    let path = args.positional(2, "path")?;
    let body = json_argument(args)?;
    let mut http = client.http_mut().await;
    println!(
        "{}",
        tools::render_public(&http.web_api(&method, &path, body, args.has("csrf")).await?)
    );
    Ok(())
}

async fn cmd_call(client: &Arc<MuseClient>, args: &Args) -> Result<()> {
    let tool = args.positional(1, "tool")?;
    let arguments = json_argument(args)?.unwrap_or_else(|| json!({}));
    println!("{}", tools::call(client, &tool, arguments).await?);
    Ok(())
}

#[cfg(test)]
mod approval_tests {
    use super::*;

    fn entry() -> Value {
        json!({
            "approval_id": "a1",
            "status": "pending",
            "host": "example.test",
            "port": 443,
            "method": "CONNECT",
            "policy_subject": "net",
            "decision": null,
            "decision_reason": "user approved the network connection",
            "decision_options": ["allow_once", "deny"],
            "requested_at_ms": 1,
            "runtime_request_trace": { "steps": vec!["x"; 400] },
            "resume_token": { "checkpoint_blob": "y".repeat(2000) },
            "caller_wait_history": vec![json!({"a": 1}); 50],
            "unknown_key": "dropped",
        })
    }

    #[test]
    fn compact_keeps_the_fields_that_decide_and_drops_the_rest() {
        let compact = compact_approval(&entry());
        assert_eq!(compact["approval_id"], "a1");
        assert_eq!(compact["host"], "example.test");
        assert_eq!(compact["port"], 443);
        // `decision_reason` is what the CLI prints and the tool description
        // promises; dropping it made a compacted row show a blank reason.
        assert_eq!(
            compact["decision_reason"], "user approved the network connection",
            "the reason a decision was recorded has to survive compaction"
        );
        assert!(compact.get("runtime_request_trace").is_none());
        assert!(compact.get("resume_token").is_none());
        assert!(compact.get("unknown_key").is_none());
    }

    // An absent field is omitted, not turned into null: null would claim the
    // gateway said "no host", which is a different statement.
    #[test]
    fn compact_omits_absent_fields_instead_of_nulling_them() {
        let compact = compact_approval(&json!({"approval_id": "a1", "status": "pending"}));
        assert_eq!(compact["approval_id"], "a1");
        assert!(compact.get("host").is_none(), "absent stays absent");
        // A field the gateway really reported as null is kept, because that is
        // a real value it chose to send.
        let with_null = compact_approval(&json!({"approval_id": "a1", "decision": null}));
        assert!(with_null.get("decision").is_some());
        assert!(with_null["decision"].is_null());
    }

    #[test]
    fn compact_is_substantially_smaller() {
        let full = serde_json::to_string(&entry()).expect("json");
        let small = serde_json::to_string(&compact_approval(&entry())).expect("json");
        assert!(
            small.len() * 10 < full.len(),
            "compaction should be an order of magnitude: {} vs {}",
            small.len(),
            full.len()
        );
    }
}

#[cfg(test)]
mod partial_tests {
    use super::*;

    #[test]
    fn a_failed_row_is_classified_as_partial() {
        let summary = json!({ "attempted": 2, "decided": 1, "failed": 1 });
        let err = ensure_all_decided(&summary).expect_err("one row failed");
        assert_eq!(exit::classify(&err), exit::Kind::Partial);
        assert!(err.to_string().contains("1 of 2 approvals"));
    }

    #[test]
    fn a_fully_decided_batch_succeeds() {
        let summary = json!({ "attempted": 2, "decided": 2, "failed": 0 });
        assert!(ensure_all_decided(&summary).is_ok());
    }
}

#[cfg(test)]
mod login_tests {
    use super::*;

    #[test]
    fn the_two_factor_method_is_picked_by_its_listed_number() {
        let methods = ["a", "b"].map(|id| http::TwoFactorMethod {
            id: id.to_string(),
            kind: http::TwoFactorKind::AuthenticatorApp,
            label: id.to_string(),
            contact: None,
        });
        let picked = two_factor_numbered(&methods, "2").expect("second method");
        assert_eq!(picked.id, "b");
        // The list starts at 1, so 0 must not wrap around or pick the first.
        for answer in ["0", "3", "", "b"] {
            assert!(
                two_factor_numbered(&methods, answer).is_err(),
                "accepted {answer:?}"
            );
        }
    }
}
