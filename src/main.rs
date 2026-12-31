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
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

const DEFAULT_REPLY_TIMEOUT: u64 = 180;

fn main() -> ExitCode {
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
            ExitCode::SUCCESS
        }
        Err(err) => {
            if let Some(code) = exit::silent_code(&err) {
                flush_streams();
                return ExitCode::from(code as u8);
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
            ExitCode::from(kind.exit_code() as u8)
        }
    }
}

fn flush_streams() {
    use std::io::Write;
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
}

async fn run(raw: Vec<String>) -> Result<()> {
    let mut state_path = http::default_state_path();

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

    let mut head = 0usize;
    while matches!(filtered.get(head).map(String::as_str), Some("--json")) {
        head += 1;
    }
    let head_command = filtered.get(head).map(String::as_str);
    let any_help = filtered.iter().any(|arg| arg == "--help" || arg == "-h");
    if head == filtered.len() || matches!(head_command, Some("help" | "--help" | "-h")) || any_help
    {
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

const GLOBAL_FLAGS: [&str; 4] = ["json", "state", "thread", "session"];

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
  muse history [--limit N] [--follow] [--interval N] [--until-idle N] [--count N]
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
  muse login <contact> [region]     Interactive OTP login
  muse login --start <contact>      Send OTP only
  muse login --finish <code>        Complete OTP
  muse logout
  muse status | ping | model | peers | avatar | quota | usage | doctor [--live]
  muse settings read|set-voice <voice-id>|set-tab-order <tab>...
  muse goals list|get|create|update|delete
  muse peers [list|inbox|invites]   Peer list, inbox, or invites
  muse peers clip <muse_id> <clip_id> --confirm
  muse experiences search <query>|details <search_ref> <result_ref>|availability <options_ref>
  muse web <METHOD> /api/... [--body JSON] [--json-file F] [--csrf]

LOW LEVEL
  muse rpc <METHOD> <path> [--body JSON] [--json-file F] [--confirm]
  muse service <SERVICE> <METHOD> <path> [--body JSON] [--json-file F] [--confirm]
  muse raw <path> [--method METHOD] [--out FILE] [--body JSON] [--json-file F]
  muse tools            List MCP tool names
  muse call <tool> [--body JSON]
  muse mcp              Serve MCP over stdio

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

    let label = resolved.label();
    Ok((resolved.session_id, Some(label)))
}

fn prompt(message: &str) -> Result<String> {
    use std::io::Write;
    eprint!("{message}");
    std::io::stderr().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(answer.trim().to_string())
}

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
        let contact = args.positional(1, "contact")?;
        let region = args.positional_opt(2).unwrap_or_else(|| "US".to_string());
        http.restart_login().await?;
        let sent = http.send_otp(&contact, &region).await?;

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
    let sent = http.send_otp(contact, &region).await?;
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
        return Err(exit::api(
            "/status returned no text; the counters are unavailable, so there is \
             nothing to report rather than zeroes",
        ));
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

async fn cmd_wake(client: &Arc<MuseClient>) -> Result<()> {
    let mut http = client.http_mut().await;
    let bootstrap = http.bootstrap().await?;
    let vm_id = bootstrap.vm_id();
    drop(http);
    if vm_id.trim().is_empty() {
        return Err(exit::api(
            "the bootstrap exposed no vm_id, so there is nothing to wake; \
             `muse doctor --live` shows what the session resolved",
        ));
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

async fn cmd_doctor(client: &Arc<MuseClient>, args: &Args, state_from_flag: bool) -> Result<()> {
    let live = args.has("live");
    let report = doctor::diagnose(client, live, doctor::Origin { state_from_flag }).await?;
    if args.has("json") {
        println!("{}", cli::render(&report.to_json()));
    } else {
        println!("{}", report.to_text());
    }
    if report.failed() {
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

async fn cmd_relay(client: &Arc<MuseClient>, args: &Args) -> Result<()> {
    let prompt = cli::prompt_from_args(args, "relay")?;

    let relay = relay_headers(args)?;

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
            client::WaitLimits {
                reply_timeout: reply_timeout(args)?,
                poll_interval: Duration::from_secs(args.flag_u64("poll")?.unwrap_or(2).max(1)),
            },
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

const UNSUBSCRIBED_INTERVAL: Duration = Duration::from_secs(2);

const MIN_READ_GAP: Duration = Duration::from_secs(1);

const SUBSCRIBE_RETRY: Duration = Duration::from_secs(if cfg!(test) { 3 } else { 30 });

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

    let mut subscription = None;
    let mut subscribe_at = last_read;

    loop {
        let longest = if subscription.is_some() && new_events.unfinished.is_empty() {
            interval
        } else {
            unsubscribed_interval
        };
        let mut pause = longest.saturating_sub(last_read.elapsed());
        if let Some(idle) = idle_limit {
            pause = pause.min(idle.saturating_sub(last_activity.elapsed()));
        }
        match &mut subscription {
            Some(open) => {
                let gap = MIN_READ_GAP.saturating_sub(last_read.elapsed());
                if let Err(err) = wait_for_news(open, pause, gap, &mut last_activity).await {
                    let now = std::time::Instant::now();

                    report_outage(&err, now >= subscribe_at);
                    subscription = None;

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

struct NewEvents {
    cursor: u64,

    unfinished: HashMap<u64, (Value, std::time::Instant)>,

    undecided: Option<Value>,
}

impl NewEvents {
    fn after(baseline: &Value) -> Self {
        let events = history_events(baseline);
        Self {
            cursor: newest_seq(baseline),

            unfinished: HashMap::new(),
            undecided: events
                .iter()
                .filter(|event| client::is_reply(event))
                .max_by_key(|event| event_seq(event))
                .filter(|event| !client::is_finished(event, Duration::ZERO))
                .cloned(),
        }
    }

    fn read(&mut self, history: &Value, now: std::time::Instant) -> (Vec<Value>, bool) {
        let mut finished = Vec::new();
        let mut changed = false;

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

    while let Some(record) = subscription.next().now_or_never() {
        let _ = record?;
        *last_activity = std::time::Instant::now();
    }
    Ok(())
}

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

fn history_events(history: &Value) -> &[Value] {
    history
        .get("chat_events")
        .and_then(Value::as_array)
        .or_else(|| history.get("result")?.get("chat_events")?.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[])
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

    if raw.contains(',') {
        return Value::Array(raw.split(',').map(|part| json!(part.trim())).collect());
    }
    json!(raw)
}

async fn cmd_rpc(client: &Arc<MuseClient>, args: &Args) -> Result<()> {
    let method = args.positional(1, "METHOD")?;
    let path = args.positional(2, "path")?;
    let params = json_argument(args)?;
    let destructive = tools::is_destructive(&method, &path);
    if destructive && !args.has("confirm") {
        bail!("{method} {path} can destroy data; add --confirm");
    }
    println!(
        "{}",
        cli::render(&client.raw_rpc(&method, &path, params).await?)
    );
    Ok(())
}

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

            if !verbose {
                pending = pending.iter().map(compact_approval).collect();
                recent = recent.iter().map(compact_approval).collect();
            }
            if args.has("json") {
                let mut payload = snapshot.clone();
                if let Some(object) = payload.as_object_mut() {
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
            let ids: Vec<String> = args.positionals.iter().skip(2).cloned().collect();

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

pub(crate) fn compact_approval(entry: &Value) -> Value {
    let mut out = serde_json::Map::new();
    for name in APPROVAL_FIELDS {
        if let Some(value) = entry.get(name) {
            out.insert(name.to_string(), value.clone());
        }
    }
    Value::Object(out)
}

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

pub(crate) fn bulk_needs_confirm(decision: &str, subjects: &[String]) -> bool {
    !is_passive_decision(decision) || subjects.is_empty()
}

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BulkTarget {
    pub approval_id: String,
    pub policy_subject: String,
}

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

pub(crate) fn bulk_decisions(targets: &[BulkTarget], decision: &str) -> Value {
    Value::Array(
        targets
            .iter()
            .map(|target| json!({ "approval_id": target.approval_id, "decision": decision }))
            .collect(),
    )
}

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

async fn cmd_service(client: &Arc<MuseClient>, args: &Args) -> Result<()> {
    let service = args.positional(1, "SERVICE")?;
    let service: u64 = service
        .parse()
        .map_err(|_| anyhow!("SERVICE must be a number; got {service}"))?;
    let method = args.positional(2, "METHOD")?.to_ascii_uppercase();
    let path = args.positional(3, "path")?;
    let params = json_argument(args)?;
    if tools::is_destructive(&method, &path) && !args.has("confirm") {
        bail!("{method} {path} can destroy data; add --confirm");
    }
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
