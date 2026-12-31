use crate::client::MuseClient;
use anyhow::Result;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

pub const PROTOCOL_VERSION: &str = "2024-11-05";

pub const MUSE_INSTRUCTIONS: &str = "\
Muse (Meta personal agent, com.facebook.aura / Hatch) tools.

Auth: the session is reused from a state file (Windows %APPDATA%/muse-mcp, else \
$XDG_CONFIG_HOME/muse-mcp or ~/.config/muse-mcp; override with MUSE_MCP_STATE, \
or MUSE_STATE when that is unset). Call \
muse_status first; only when it reports signed_in=false do you need muse_login_start then \
muse_login_verify with a code the user reads back.

Transports behind the tools: /api/* on muse.ai with browser cookies, /hatch/* on \
hatch-api.meta.ai with a bearer token, and a Noise-encrypted WebSocket to the VM for \
chat, goals, and the file API. Chat replies are not returned by the submit call, so \
muse_ask and muse_relay poll history until the turn finishes.

Files: /fs/* is confined to the VM workspace and rejects absolute paths and traversal. \
Paths are workspace-relative: pass 'AGENTS.md', not '/workspace/AGENTS.md'. \
The file API is the only file path this server exposes: anything outside the workspace, \
including /etc and /var, has to be asked of the agent through muse_ask.

Sub-chats: thread ids are derived from the name, so the same name always resumes the \
same conversation. An unknown name is not created implicitly.

Relay turns (DSH<->Muse): muse_relay puts museSessionId, dshSessionId, and dshModel \
on the wire. There is no per-turn request id: the transport generates its own \
x-request-id, and the relay turn is correlated through the returned sent_message_id \
instead.

Destructive calls (muse_rpc DELETE/PUT/PATCH, muse_fs_delete, muse_goals delete, \
muse_session_action delete) need confirm=true.";

type SharedWriter = Arc<tokio::sync::Mutex<tokio::io::Stdout>>;

const MAX_CONCURRENT_TOOLS: usize = 8;

pub struct Server {
    client: Arc<MuseClient>,
}

impl Server {
    pub fn new(client: Arc<MuseClient>) -> Self {
        Self { client }
    }

    pub async fn serve_stdio(&self) -> Result<()> {
        let stdin = tokio::io::stdin();
        let mut reader = tokio::io::BufReader::new(stdin);
        let stdout: SharedWriter = Arc::new(tokio::sync::Mutex::new(tokio::io::stdout()));
        let (write_failed_tx, mut write_failed_rx) = tokio::sync::watch::channel(false);
        let semaphore = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_TOOLS));
        let mut tasks = tokio::task::JoinSet::new();
        let mut write_broken = false;
        let mut line = String::new();
        loop {
            line.clear();
            let read = tokio::select! {
                result = reader.read_line(&mut line) => result?,
                _ = write_failed_rx.changed() => {
                    if *write_failed_rx.borrow() {
                        write_broken = true;
                        break;
                    }
                    continue;
                }
            };
            if read == 0 {
                break;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let request: Value = match serde_json::from_str(trimmed) {
                Ok(value) => value,
                Err(err) => {
                    let response =
                        error_response(Value::Null, -32700, &format!("parse error: {err}"));
                    if let Err(err) = write_line(&stdout, &response.to_string()).await {
                        if stdout_closed(&err) {
                            write_broken = true;
                            break;
                        }
                        return Err(err.into());
                    }
                    continue;
                }
            };
            let id = request.get("id").cloned();
            let method = request
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let params = request.get("params").cloned().unwrap_or(Value::Null);

            if method == "tools/call" {
                let Some(id) = id else {
                    continue;
                };
                let Ok(permit) = semaphore.clone().acquire_owned().await else {
                    break;
                };
                let client = self.client.clone();
                let stdout = stdout.clone();
                let failed = write_failed_tx.clone();
                tasks.spawn(async move {
                    let _permit = permit;
                    let outcome = call_tool(&client, params).await;
                    let response = match outcome {
                        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                        Err((code, message)) => error_response(id, code, &message),
                    };
                    if write_line(&stdout, &response.to_string()).await.is_err() {
                        let _ = failed.send(true);
                    }
                });
                continue;
            }

            if let Some(outcome) = self.dispatch(method) {
                let Some(id) = id else {
                    continue;
                };
                let response = match outcome {
                    Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                    Err((code, message)) => error_response(id, code, &message),
                };
                if let Err(err) = write_line(&stdout, &response.to_string()).await {
                    if stdout_closed(&err) {
                        write_broken = true;
                        break;
                    }
                    return Err(err.into());
                }
            }
        }
        if write_broken {
            tasks.abort_all();
        }
        while let Some(result) = tasks.join_next().await {
            if let Err(err) = result {
                if err.is_panic() && !write_broken {
                    return Err(anyhow::anyhow!("MCP tool task failed: {err}"));
                }
            }
        }
        Ok(())
    }

    fn dispatch(&self, method: &str) -> Option<Result<Value, (i64, String)>> {
        match method {
            "initialize" => Some(Ok(json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": {
                    "name": "muse-mcp",
                    "version": env!("CARGO_PKG_VERSION"),
                },
                "instructions": MUSE_INSTRUCTIONS,
            }))),
            "notifications/initialized" | "initialized" => None,
            "ping" => Some(Ok(json!({}))),
            "tools/list" => Some(Ok(json!({ "tools": crate::tools::definitions() }))),
            other => Some(Err((-32601, format!("method not found: {other}")))),
        }
    }
}

async fn call_tool(client: &Arc<MuseClient>, params: Value) -> Result<Value, (i64, String)> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or((-32602, "tools/call requires a tool name".to_string()))?;
    let arguments = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    match crate::tools::call(client, name, arguments).await {
        Ok(payload) => Ok(json!({
            "content": [{ "type": "text", "text": payload }],
            "isError": false,
        })),
        Err(err) => Ok(json!({
            "content": [{ "type": "text", "text": format!("{}", err) }],
            "isError": true,
        })),
    }
}

async fn write_line(stdout: &SharedWriter, line: &str) -> std::io::Result<()> {
    let mut out = stdout.lock().await;
    out.write_all(line.as_bytes()).await?;
    out.write_all(b"\n").await?;
    out.flush().await
}

fn stdout_closed(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
    )
}

fn error_response(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message },
    })
}
