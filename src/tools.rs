use crate::client::MuseClient;
use crate::exit;
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;

pub fn definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "muse_status",
            "description": "Report whether a Muse session is stored, whether it still validates, and where the state file lives.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        }),
        json!({
            "name": "muse_login_start",
            "description": "Begin Muse OTP login: primes the browser session and sends a one-time code to an email address or phone number.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "contact_point": { "type": "string", "description": "Email address or E.164 phone number registered with Meta" },
                    "region": { "type": "string", "description": "Two-letter region hint for the OTP delivery (default US)" }
                },
                "required": ["contact_point"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "muse_login_verify",
            "description": "Complete Muse OTP login with the code the user received. Saves the session for later calls.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "otp_code": { "type": "string", "description": "One-time code from the email or SMS" }
                },
                "required": ["otp_code"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "muse_logout",
            "description": "Sign out of Muse and delete the stored session cookies.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        }),
        json!({
            "name": "muse_approvals",
            "description": "List, inspect, or decide the agent approvals that gate tool execution inside Muse. Approvals live on the sentinel gateway service, not the daemon; every /approvals route 404s on the daemon and 200s on service 1. Each entry carries approval_id, host, path, method, decision and decision_reason. Decisions use the lowercase enum allow_once / allow_session / allow_today / allow_always / auto_allow / deny / deny_always. Anything other than allow_once or deny grants access past the request already waiting, so it needs confirm=true.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["list", "show", "decide"], "description": "Defaults to list" },
                    "approval_id": { "type": "string", "description": "Required for show; on decide, one id (approval_ids is the batch form)" },
                    "approval_ids": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "decide: several ids resolved by ONE /approvals/batch-decide request. Deciding a page of twenty-odd network approvals one call at a time timed out at 45 s in practice."
                    },
                    "verbose": { "type": "boolean", "description": "list: return the whole approval objects instead of the decision-relevant fields (default false)" },
                    "pending_only": { "type": "boolean", "description": "list: omit recent, so only what still needs a decision is returned" },
                    "all_pending": { "type": "boolean", "description": "decide: apply the decision to every pending approval, in one batch request. Requires confirm=true unless the decision is allow_once or deny." },
                    "policy_subject": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "decide with all_pending: only pending approvals whose policy_subject matches one of these (tool.exec, tool.hooks, runtime.detached_exec, ...). Omit to select all."
                    },
                    "dry_run": { "type": "boolean", "description": "decide: resolve the selection and report what would be decided, without sending it" },
                    "decision": {
                        "type": "string",
                        "enum": ["allow_once", "allow_session", "allow_today", "allow_always", "auto_allow", "deny", "deny_always"],
                        "description": "Required for decide"
                    },
                    "confirm": { "type": "boolean", "description": "Required for any decision other than allow_once or deny" },
                    "limit": { "type": "integer", "description": "Maximum recent entries to list (default 20)", "minimum": 1 }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "muse_ping",
            "description": "Round-trip the Hatch gateway over the encrypted channel to verify the VM connection.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        }),
        json!({
            "name": "muse_model",
            "description": "Read the agent model descriptor advertised by the Hatch VM.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        }),
        json!({
            "name": "muse_peers",
            "description": "The other Muses this account is connected to. action=list (default) reports each relationship status, trust preset and last activity; inbox reports pending requests; invites reports issued invites and their state; clip sends a clip to a peer and needs confirm=true because it changes the relationship.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["list", "inbox", "invites", "clip"] },
                    "muse_id": { "type": "string", "description": "Peer muse id, for action=clip" },
                    "clip_id": { "type": "string", "description": "Clip id, for action=clip" },
                    "confirm": { "type": "boolean", "description": "Required for action=clip" }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "muse_experiences",
            "description": "Destination search and the booking flow behind it. action=search takes query and returns results with their refs; details takes search_ref and result_ref from that search; availability takes the options_ref a search/detail returns. Routes that the server has closed answer 403 from the ACL.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["search", "details", "availability"] },
                    "query": { "type": "string", "description": "Search text, for action=search" },
                    "search_ref": { "type": "string", "description": "For action=details" },
                    "result_ref": { "type": "string", "description": "For action=details" },
                    "options_ref": { "type": "string", "description": "For action=availability" }
                },
                "required": ["action"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "muse_avatar",
            "description": "Whether this account may use the Muse Charm avatar assets.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        }),
        json!({
            "name": "muse_sessions",
            "description": "List Muse conversation sessions for the signed-in account.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        }),
        json!({
            "name": "muse_history",
            "description": "Fetch conversation history (messages, tool calls, media references) for a session or the primary chat.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": { "type": "string", "description": "Session id from muse_sessions; omit for the primary chat" },
                    "limit": { "type": "integer", "description": "Maximum number of transcript entries (default 40)", "minimum": 1, "maximum": 500 }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "muse_ask",
            "description": "Send a prompt to Muse and wait for the assistant reply. Text plus optional image attachments. Set wait_for_reply=false to only get the submission acknowledgement.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "prompt": { "type": "string", "description": "Message to send to the agent" },
                    "session_id": { "type": "string", "description": "Continue an existing session; omit for the primary chat" },
                    "attachments": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Absolute paths to files to attach"
                    },
                    "attachment_kind": {
                        "type": "string",
                        "enum": ["image", "file"],
                        "description": "How to deliver attachments. image (default) inlines them so the agent can look at them and requires an image extension; file stores them in the VM workspace under user/files and references them as text."
                    },
                    "wait_for_reply": { "type": "boolean", "description": "Poll history for the assistant reply (default true)" },
                    "reply_timeout_sec": { "type": "integer", "description": "How long to wait for the reply (default 180)", "minimum": 5, "maximum": 1800 }
                },
                "required": ["prompt"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "muse_relay",
            "description": "Send one prompt to Muse on the relay path. The server resolves museSessionId, dshSessionId, and dshModel, refuses anything it cannot attribute, and prepends a [muse-relay] block to the body itself, matching the format Muse uses toward DSH; the same three values also go on the wire as headers. Do not write a [muse-relay] block into prompt: a block contradicting the resolved values is an error, and an identical one is stripped. museSessionId is required and must be a lower-case UUID. dshSessionId comes from DSH_SESSION_ID and dshModel from DSH_MODEL when omitted; a value that disagrees with the environment is refused, and neither is ever invented. There is no request id: correlate the turn through sent_message_id. Each delivery is recorded in relay-audit.jsonl next to the session state, with the three values and the outcome but not the body. Attachments go through attachment_kind: image (default, inlined so the agent can look at it) or file (stored under user/files in the VM workspace and referenced as text).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "prompt": { "type": "string", "description": "Message to deliver to the Muse agent" },
                    "museSessionId": { "type": "string", "description": "Required. The Muse conversation the message is delivered to, as a lower-case UUID. A name or a malformed id is refused before delivery." },
                    "dshSessionId": { "type": "string", "description": "The sending DSH session. Filled from DSH_SESSION_ID when omitted; a value that disagrees with it is refused." },
                    "dshModel": { "type": "string", "description": "The model the sending DSH turn is running on, e.g. deepseek/v4.1-flash-eco. Filled from DSH_MODEL when omitted; a value that disagrees with it is refused, and a missing one is an error rather than a guess." },
                    "attachments": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Absolute paths to files to attach"
                    },
                    "attachment_kind": {
                        "type": "string",
                        "enum": ["image", "file"],
                        "description": "How to deliver attachments: image inlines them, file stores them in the VM workspace."
                    },
                    "reply_timeout_sec": { "type": "integer", "description": "How long to wait for the reply (default 180)", "minimum": 5, "maximum": 1800 }
                },
                "required": ["prompt"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "muse_cancel",
            "description": "Cancel an in-flight agent turn for a session.",
            "inputSchema": {
                "type": "object",
                "properties": { "session_id": { "type": "string" } },
                "required": ["session_id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "muse_fs_list",
            "description": "List a directory inside the Muse VM workspace.",
            "inputSchema": {
                "type": "object",
                "properties": { "path": { "type": "string", "description": "Workspace-relative path (empty for the workspace root)" } },
                "required": ["path"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "muse_fs_stat",
            "description": "Stat one path inside the Muse VM workspace.",
            "inputSchema": {
                "type": "object",
                "properties": { "path": { "type": "string" } },
                "required": ["path"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "muse_fs_read",
            "description": "Read a file from the Muse VM workspace. Text comes back inline as utf8. A window that does not start on a UTF-8 character boundary returns base64 even for a text file, so shift offset by a byte or two when that happens.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "offset": { "type": "integer", "description": "Start byte offset (default 0)", "minimum": 0 },
                    "max_bytes": { "type": "integer", "description": "Byte cap for the read (default 262144)", "minimum": 1, "maximum": 8388608 },
                    "encoding": { "type": "string", "enum": ["utf8", "base64"], "description": "How to render the bytes (default utf8)" }
                },
                "required": ["path"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "muse_fs_write",
            "description": "Write a text file into the Muse VM workspace, creating parents as needed.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "text": { "type": "string" },
                    "append": { "type": "boolean", "description": "Append instead of overwriting (default false)" }
                },
                "required": ["path", "text"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "muse_fs_upload",
            "description": "Upload a local file into the Muse VM workspace in 512 KiB chunks with staged rename for multi-chunk transfers. Same operation as muse_fs_put; both names exist for callers written against either one.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "local_path": { "type": "string", "description": "Absolute path on this machine" },
                    "remote_path": { "type": "string", "description": "Workspace-relative destination" }
                },
                "required": ["local_path", "remote_path"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "muse_fs_delete",
            "description": "Delete a path inside the Muse VM workspace. The gateway has no restore route, so deletion is final. Use recursive=true only to remove a whole directory and pass confirm=true to confirm the deletion.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "recursive": { "type": "boolean", "description": "Delete directories recursively (default false)" },
                    "confirm": { "type": "boolean", "description": "Required to confirm irreversible deletion" }
                },
                "required": ["path", "confirm"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "muse_fs_rename",
            "description": "Move or rename a path inside the Muse VM workspace.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "source": { "type": "string" },
                    "destination": { "type": "string" }
                },
                "required": ["source", "destination"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "muse_fs_search",
            "description": "Search filenames and extensions inside the Muse VM workspace.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Substring of the file name (optional if extensions given)" },
                    "extensions": { "type": "array", "items": { "type": "string" }, "description": "Extensions to match, e.g. [\"md\", \"txt\"]" }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "muse_fs_library",
            "description": "Browse the file library presets: recents, media, artifacts.",
            "inputSchema": {
                "type": "object",
                "properties": { "preset": { "type": "string", "enum": ["recents", "media", "artifacts"] } },
                "required": ["preset"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "muse_fs_mkdir",
            "description": "Create a directory inside the Muse VM workspace.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "recursive": { "type": "boolean", "description": "Create parents (default true)" }
                },
                "required": ["path"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "muse_fs_download",
            "description": "Download a workspace file to this machine byte-exactly (binary safe).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "remote_path": { "type": "string" },
                    "local_path": { "type": "string", "description": "Absolute destination path" }
                },
                "required": ["remote_path", "local_path"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "muse_fs_put",
            "description": "Upload a local file into the workspace in 512 KiB chunks (staged rename for multi-chunk). Same operation as muse_fs_upload.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "local_path": { "type": "string", "description": "Absolute source path" },
                    "remote_path": { "type": "string", "description": "Workspace-relative destination" }
                },
                "required": ["local_path", "remote_path"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "muse_raw",
            "description": "Fetch any gateway path that answers with bytes (e.g. /fs/export) and save it locally. Use this when the body is not JSON.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "method": { "type": "string", "enum": ["GET", "POST"], "description": "Defaults to GET" },
                    "path": { "type": "string" },
                    "params": { "type": "object" },
                    "local_path": { "type": "string", "description": "Where to write the bytes" },
                    "timeout_sec": { "type": "integer" }
                },
                "required": ["path", "local_path"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "muse_account_get",
            "description": "Call a read-only Muse account REST endpoint (hatch-api.meta.ai). Example paths: /hatch/viewer/profile, /hatch/activation_statuses, /hatch/tos_status.",
            "inputSchema": {
                "type": "object",
                "properties": { "path": { "type": "string", "description": "Absolute API path beginning with /hatch/" } },
                "required": ["path"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "muse_account_post",
            "description": "Call a Muse account REST endpoint with a JSON body. Only non-destructive account operations are intended.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "body": { "type": "object", "description": "JSON request body" }
                },
                "required": ["path"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "muse_quota",
            "description": "Report the subscription tier, usage percentage with its denominator, reset time, and top-up balance. The percentage alone is not the answer; this returns the fields that give it meaning.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        }),
        json!({
            "name": "muse_usage",
            "description": "Exact token counters: lifetime and session input/output, subagent split, context used against the window, plus the quota fields. The subscription API only exposes a percentage, so the counters come from the /status command; derived values state their basis.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": { "type": "string", "description": "Conversation id; defaults to the primary chat" },
                    "reply_timeout_sec": { "type": "integer" }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "muse_slash",
            "description": "Send one of the app's documented slash commands (/status, /compact, /clear, /usage on|off, /stop, /latest, /activity) as a chat turn, or list them with action=list. The gateway interprets the leading /name.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["send", "list"], "description": "Defaults to send" },
                    "command": { "type": "string", "description": "Name with or without a leading slash, e.g. /status" },
                    "args": { "type": "array", "items": { "type": "string" }, "description": "Arguments such as [\"on\"] for /usage" },
                    "session_id": { "type": "string", "description": "Conversation id; defaults to the primary chat" },
                    "reply_timeout_sec": { "type": "integer" }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "muse_goals",
            "description": "Manage goals: list, get, create, update, delete. create requires title, summary, description. update accepts title/summary/description/status/emoji/momentum. delete needs confirm=true.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["list", "get", "create", "update", "delete"], "description": "Defaults to list" },
                    "goal_id": { "type": "string", "description": "goal_… id for get/update/delete" },
                    "title": { "type": "string" },
                    "summary": { "type": "string" },
                    "description": { "type": "string" },
                    "emoji": { "type": "string" },
                    "status": { "type": "string", "enum": ["active", "paused", "retired", "completed"] },
                    "momentum": { "type": "string" },
                    "include_archived": { "type": "boolean" },
                    "confirm": { "type": "boolean", "description": "Required for delete" }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "muse_rpc",
            "description": "Call any Hatch gateway route directly (escape hatch). GET/POST/PUT/PATCH/DELETE. Verified readable: /api/goals, /api/activity, /api/artifacts, /api/connectors, /api/tasks, /api/feed, /api/identity, /api/chat/*, /api/session/*, /api/voice/*, /api/idea-cards, /api/onboarding/*, /api/navigation/tab-order, /api/product-improvements, /api/podcasts/feed, /api/computer/context. Closed to this client by the endpoint ACL (403 matched route missing from endpoint ACL): POST /api/tasks/shell, POST /api/connectors, POST /api/navigation/tab-order, /api/browser/lease, /api/feed/prompt, /api/artifacts/placement, /api/artifacts/save, /api/chat/delete-turn. Do not exist (404): /api/approvals*, /api/permissions/*, /api/spaces*, /api/exec, /api/terminal, /api/shell. Destructive verbs require confirm=true.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "method": { "type": "string", "enum": ["GET", "POST", "PUT", "PATCH", "DELETE"] },
                    "path": { "type": "string", "description": "Gateway path beginning with '/' (query string allowed)" },
                    "params": { "type": "object", "description": "Query parameters for GET, JSON body otherwise" },
                    "confirm": { "type": "boolean", "description": "Acknowledge destructive DELETE/PUT/PATCH calls" }
                },
                "required": ["method", "path"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "muse_web_api",
            "description": "Call any muse.ai browser API route directly with the stored cookies (escape hatch). Covers routes the mobile client does not use, e.g. /api/hatch/vm/wake, /api/hatch/token, /api/client-version, /api/consent/status, /api/logout.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "method": { "type": "string", "enum": ["GET", "POST", "PUT", "PATCH", "DELETE"] },
                    "path": { "type": "string", "description": "API path beginning with '/'" },
                    "body": { "type": "object", "description": "JSON body for non-GET methods" },
                    "use_csrf": { "type": "boolean", "description": "Attach x-hatch-csrf-token (needed by /api/auth/native/*)" }
                },
                "required": ["method", "path"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "muse_session_action",
            "description": "Change a conversation session: rename, pin, unpin, archive, unarchive, delete.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["rename", "pin", "unpin", "archive", "unarchive", "delete"] },
                    "session_id": { "type": "string" },
                    "title": { "type": "string", "description": "New title (rename only)" },
                    "confirm": { "type": "boolean", "description": "Required for delete" }
                },
                "required": ["action", "session_id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "muse_threads",
            "description": "List the primary conversation and every side thread (sub-chat), newest first.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        }),
        json!({
            "name": "muse_thread",
            "description": "Create or manage a named sub-chat. Thread ids are derived from the name, so the same name always resumes the same sub-chat. Keeps experiments out of the primary conversation.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["new", "rename", "pin", "unpin", "archive", "unarchive", "delete"], "description": "Defaults to new" },
                    "name": { "type": "string", "description": "Thread name used with --thread" },
                    "prompt": { "type": "string", "description": "Opening prompt when creating" },
                    "title": { "type": "string", "description": "New title for rename" },
                    "confirm": { "type": "boolean", "description": "Required for delete" },
                    "timeout_sec": { "type": "integer" }
                },
                "required": ["name"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "muse_settings",
            "description": "Read or change agent settings. action=read returns eight sections: model, identity, tab_order, product_improvements, voice_active, chat_themes, onboarding_tasks, onboarding_variants. The gateway has no permissions endpoint, so permissions cannot be read or set here. set_tab_order and set_voice are the only writable actions.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["read", "set_tab_order", "set_voice"], "description": "Defaults to read" },
                    "tab_order": { "type": "array", "items": { "type": "string" }, "description": "Ordered tab identifiers for set_tab_order" },
                    "voice_id": { "type": "string", "description": "Voice identifier for set_voice" }
                },
                "additionalProperties": false
            }
        }),
    ]
}

pub async fn call(client: &Arc<MuseClient>, name: &str, args: Value) -> Result<String> {
    match name {
        "muse_status" => {
            let mut http = client.http_mut().await;
            let check = http.auth_check().await?;
            Ok(pretty(json!({
                "state_path": client.state_path().display().to_string(),
                "signed_in": check.get("ok").and_then(Value::as_bool).unwrap_or(false),
                "auth_check": check,
            })))
        }
        "muse_login_start" => {
            let contact = required_str(&args, "contact_point")?;
            let region = args
                .get("region")
                .and_then(Value::as_str)
                .unwrap_or("US")
                .to_string();
            let mut http = client.http_mut().await;
            http.restart_login().await?;
            let sent = http.send_otp(&contact, &region).await?;
            Ok(pretty(json!({
                "contact_point": contact,
                "region": region,
                "result": sent,
                "next": "Call muse_login_verify with the code that arrived.",
            })))
        }
        "muse_login_verify" => {
            let code = required_str(&args, "otp_code")?;
            let mut http = client.http_mut().await;
            let confirmed = http.confirm_otp(&code).await?;

            crate::http::require_two_factor_done(&confirmed).map_err(|err| {
                exit::auth(format!(
                    "{err}; stop this MCP server first and start it again afterwards"
                ))
            })?;
            let saved = http.save_account().await.ok();
            let check = http.auth_check().await?;
            let ok = check.get("ok").and_then(Value::as_bool).unwrap_or(false);
            if !ok {
                return Err(exit::auth(format!(
                    "Muse accepted the code but the session did not validate: {}",
                    pretty(check.clone())
                )));
            }
            Ok(pretty(json!({
                "signed_in": true,
                "confirm": confirmed,
                "save_account": saved,
                "auth_check": check,
            })))
        }
        "muse_logout" => {
            let mut http = client.http_mut().await;
            client.disconnect().await;
            let result = http.logout().await?;
            Ok(pretty(json!({ "signed_out": true, "result": result })))
        }
        "muse_approvals" => {
            let action = args.get("action").and_then(Value::as_str).unwrap_or("list");
            match action {
                "list" => {
                    let snapshot = client.approvals().await?;
                    let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(20) as usize;

                    let verbose = args
                        .get("verbose")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let pending_only = args
                        .get("pending_only")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let mut pending: Vec<Value> = snapshot
                        .get("pending")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let mut recent: Vec<Value> = snapshot
                        .get("recent")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default()
                        .into_iter()
                        .take(limit)
                        .collect();
                    if pending_only {
                        recent.clear();
                    }
                    if !verbose {
                        pending = pending
                            .iter()
                            .map(crate::approvals::compact_approval)
                            .collect();
                        recent = recent
                            .iter()
                            .map(crate::approvals::compact_approval)
                            .collect();
                    }
                    Ok(pretty(json!({
                        "emitted_at_ms": snapshot.get("emitted_at_ms").cloned().unwrap_or(Value::Null),
                        "next_cursor": snapshot.get("next_cursor").cloned().unwrap_or(Value::Null),
                        "pending_count": pending.len(),
                        "pending": pending,
                        "recent": recent,
                        "compact": !verbose,
                    })))
                }
                "show" => {
                    let approval_id = required_str(&args, "approval_id")?;
                    let snapshot = client.approvals().await?;
                    let mut found = None;
                    for key in ["pending", "pending_approvals", "recent"] {
                        let Some(list) = snapshot.get(key).and_then(Value::as_array) else {
                            continue;
                        };
                        if let Some(entry) = list.iter().find(|entry| {
                            entry.get("approval_id").and_then(Value::as_str)
                                == Some(approval_id.as_str())
                        }) {
                            found = Some(entry.clone());
                            break;
                        }
                    }
                    let approval =
                        found.ok_or_else(|| anyhow!("no approval with id {approval_id}"))?;
                    Ok(pretty(approval))
                }
                "decide" => {
                    let bulk = args
                        .get("all_pending")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                        || args
                            .get("policy_subject")
                            .and_then(Value::as_array)
                            .map(|list| !list.is_empty())
                            .unwrap_or(false);
                    if bulk {
                        let decision = required_str(&args, "decision")?;
                        if !crate::approvals::DECISIONS.contains(&decision.as_str()) {
                            bail!(
                                "unknown decision `{decision}`; expected one of {}",
                                crate::approvals::DECISIONS.join(", ")
                            );
                        }
                        let subjects: Vec<String> = args
                            .get("policy_subject")
                            .and_then(Value::as_array)
                            .map(|list| {
                                list.iter()
                                    .filter_map(Value::as_str)
                                    .map(str::to_string)
                                    .collect()
                            })
                            .unwrap_or_default();

                        if crate::approvals::bulk_needs_confirm(&decision, &subjects)
                            && !args
                                .get("confirm")
                                .and_then(Value::as_bool)
                                .unwrap_or(false)
                        {
                            bail!(
                                "{decision} on {} needs confirm=true: sweeping the whole queue \
                                 grants every waiting request at once. Narrow it with \
                                 policy_subject, or pass confirm=true.",
                                if subjects.is_empty() {
                                    "the whole pending queue"
                                } else {
                                    "this selection"
                                }
                            );
                        }
                        let snapshot = client.approvals().await?;
                        let targets = crate::approvals::select_pending(&snapshot, &subjects);
                        let breakdown = crate::approvals::bulk_breakdown(&targets);
                        if targets.is_empty() {
                            return Ok(pretty(json!({
                                "selected": 0,
                                "decision": decision,
                                "subjects": subjects,
                                "by_policy_subject": breakdown,
                                "attempted": 0,
                                "decided": 0,
                                "failed": 0,
                                "note": "no pending approval matched the selection",
                            })));
                        }
                        if args
                            .get("dry_run")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                        {
                            let ids: Vec<&str> =
                                targets.iter().map(|t| t.approval_id.as_str()).collect();
                            return Ok(pretty(json!({
                                "selected": targets.len(),
                                "decision": decision,
                                "subjects": subjects,
                                "by_policy_subject": breakdown,
                                "approval_ids": ids,
                                "attempted": 0,
                                "decided": 0,
                                "failed": 0,
                                "dry_run": true,
                            })));
                        }
                        let result = client
                            .decide_approvals(crate::approvals::bulk_decisions(&targets, &decision))
                            .await?;
                        let mut summary = crate::approvals::decide_summary(&result);
                        if let Some(object) = summary.as_object_mut() {
                            object.insert("selected".to_string(), json!(targets.len()));
                            object.insert("subjects".to_string(), json!(subjects));
                            object.insert("by_policy_subject".to_string(), breakdown);
                            object.insert("dry_run".to_string(), json!(false));
                        }
                        return Ok(pretty(summary));
                    }

                    let mut ids: Vec<String> = Vec::new();
                    match args.get("approval_ids") {
                        None => {}

                        Some(Value::String(one)) => ids.push(one.clone()),
                        Some(Value::Array(list)) => {
                            for value in list {
                                let id = value.as_str().ok_or_else(|| {
                                    anyhow!("approval_ids must contain only strings")
                                })?;
                                ids.push(id.to_string());
                            }
                        }
                        Some(other) => {
                            bail!("approval_ids must be an array of strings, not {other}")
                        }
                    }
                    if let Some(single) = args.get("approval_id").and_then(Value::as_str) {
                        ids.push(single.to_string());
                    }

                    ids = ids
                        .into_iter()
                        .map(|id| id.trim().to_string())
                        .filter(|id| !id.is_empty())
                        .collect();
                    let mut seen = std::collections::HashSet::new();
                    ids.retain(|id| seen.insert(id.clone()));
                    if ids.is_empty() {
                        bail!("decide needs approval_id or approval_ids");
                    }
                    let decision = required_str(&args, "decision")?;
                    if !crate::approvals::DECISIONS.contains(&decision.as_str()) {
                        bail!(
                            "unknown decision `{decision}`; expected one of {}",
                            crate::approvals::DECISIONS.join(", ")
                        );
                    }
                    if !crate::approvals::is_passive_decision(&decision)
                        && !args
                            .get("confirm")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                    {
                        bail!(
                            "{decision} grants access beyond this one call; pass confirm=true. \
                             Use allow_once for a single request."
                        );
                    }
                    let decisions: Vec<Value> = ids
                        .iter()
                        .map(|id| json!({ "approval_id": id, "decision": decision }))
                        .collect();
                    let result = client.decide_approvals(Value::Array(decisions)).await?;
                    Ok(pretty(crate::approvals::decide_summary(&result)))
                }
                other => bail!("unknown approvals action {other}; expected list/show/decide"),
            }
        }
        "muse_ping" => Ok(pretty(client.ping().await?)),
        "muse_model" => Ok(pretty(client.model().await?)),
        "muse_peers" => {
            let action = args.get("action").and_then(Value::as_str).unwrap_or("list");
            match action {
                "list" => Ok(pretty(client.peers().await?)),
                "inbox" => Ok(pretty(client.peers_inbox().await?)),
                "invites" => Ok(pretty(client.peers_invites().await?)),
                "clip" => {
                    let muse_id = required_str(&args, "muse_id")?;
                    let clip_id = required_str(&args, "clip_id")?;
                    if !args
                        .get("confirm")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                    {
                        return Err(anyhow!(
                            "action=clip changes the peer relationship; pass confirm=true to send it"
                        ));
                    }
                    Ok(pretty(client.peer_pair_clip(&muse_id, &clip_id).await?))
                }
                other => Err(anyhow!("unknown peers action: {other}")),
            }
        }
        "muse_experiences" => {
            let action = required_str(&args, "action")?;
            match action.as_str() {
                "search" => {
                    let query = required_str(&args, "query")?;
                    Ok(pretty(client.experiences_search(&query).await?))
                }
                "details" => {
                    let search_ref = required_str(&args, "search_ref")?;
                    let result_ref = required_str(&args, "result_ref")?;
                    Ok(pretty(
                        client.experiences_details(&search_ref, &result_ref).await?,
                    ))
                }
                "availability" => {
                    let options_ref = required_str(&args, "options_ref")?;
                    Ok(pretty(client.experiences_availability(&options_ref).await?))
                }
                other => Err(anyhow!("unknown experiences action: {other}")),
            }
        }
        "muse_avatar" => Ok(pretty(client.avatar_eligibility().await?)),
        "muse_sessions" => Ok(pretty(client.sessions().await?)),
        "muse_history" => {
            let session_id = args.get("session_id").and_then(Value::as_str);
            let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(40) as u32;
            Ok(pretty(client.history(session_id, limit).await?))
        }
        "muse_relay" => {
            let prompt = required_str(&args, "prompt")?;

            let envelope = crate::relay::RelayEnvelope::resolve(
                args.get("museSessionId").and_then(Value::as_str),
                args.get("dshSessionId").and_then(Value::as_str),
                args.get("dshModel").and_then(Value::as_str),
                &prompt,
            )?;
            let headers = envelope.to_headers()?;
            let timeout = args
                .get("reply_timeout_sec")
                .and_then(Value::as_u64)
                .unwrap_or(180);
            let attachments: Vec<PathBuf> = args
                .get("attachments")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(PathBuf::from)
                        .collect()
                })
                .unwrap_or_default();
            let started = std::time::Instant::now();
            let outcome = client
                .ask_and_wait_with_headers(
                    &envelope.body,
                    Some(&envelope.muse_session_id),
                    &attachments,
                    crate::client::AttachmentKind::File,
                    crate::client::WaitLimits {
                        reply_timeout: std::time::Duration::from_secs(timeout.clamp(5, 1800)),
                        poll_interval: std::time::Duration::from_secs(2),
                    },
                    &headers,
                )
                .await;

            let (delivered, detail) = match &outcome {
                Ok(outcome) => (true, outcome.sent_message_id.clone()),
                Err(err) => (false, Some(err.to_string())),
            };
            crate::relay::write_audit(
                client.state_path(),
                &json!({
                    "at_ms": crate::relay::now_ms(),
                    "tool": "muse_relay",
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
            Ok(pretty(json!({
                "relay": envelope.to_json(),
                "session_id": outcome.session_id,
                "sent_message_id": outcome.sent_message_id,
                "replied": !text.is_empty(),
                "text": text,
                "elapsed_ms": started.elapsed().as_millis() as u64,
            })))
        }
        "muse_ask" => {
            let prompt = required_str(&args, "prompt")?;
            let session_id = args.get("session_id").and_then(Value::as_str);
            let wait = args
                .get("wait_for_reply")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let timeout = args
                .get("reply_timeout_sec")
                .and_then(Value::as_u64)
                .unwrap_or(180);
            let attachments: Vec<PathBuf> = args
                .get("attachments")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(PathBuf::from)
                        .collect()
                })
                .unwrap_or_default();
            let kind = attachment_kind(&args)?;

            if !wait {
                let events = client
                    .ask(
                        &prompt,
                        session_id,
                        &attachments,
                        kind,
                        std::time::Duration::from_secs(45),
                    )
                    .await?;
                return Ok(pretty(json!({
                    "event_count": events.len(),
                    "events": events,
                    "note": "wait_for_reply=false: only the submission acknowledgement is reported",
                })));
            }

            let outcome = client
                .ask_and_wait(
                    &prompt,
                    session_id,
                    &attachments,
                    kind,
                    std::time::Duration::from_secs(timeout),
                    std::time::Duration::from_secs(2),
                )
                .await?;
            let replied = !outcome.reply.is_null();
            Ok(pretty(json!({
                "session_id": outcome.session_id,
                "sent_message_id": outcome.sent_message_id,
                "replied": replied,
                "reply": outcome.reply,
                "ack": outcome.events,
                "history": if replied { Value::Null } else { outcome.history.unwrap_or(Value::Null) },
            })))
        }
        "muse_cancel" => {
            let session_id = required_str(&args, "session_id")?;
            Ok(pretty(client.cancel_stream(&session_id).await?))
        }
        "muse_fs_list" => {
            let path = args.get("path").and_then(Value::as_str).unwrap_or("");
            Ok(pretty(client.fs_list(path).await?))
        }
        "muse_fs_stat" => {
            let path = required_str(&args, "path")?;
            Ok(pretty(client.fs_stat(&path).await?))
        }
        "muse_fs_read" => {
            let path = required_str(&args, "path")?;
            if let Some(offset) = args.get("offset").and_then(Value::as_u64) {
                if offset > 0 {
                    let max_bytes = args
                        .get("max_bytes")
                        .and_then(Value::as_u64)
                        .unwrap_or(262_144) as usize;
                    let (bytes, text) = client.fs_read_window(&path, offset, max_bytes).await?;
                    let encoding = args
                        .get("encoding")
                        .and_then(Value::as_str)
                        .unwrap_or("utf8");
                    let rendered = if encoding == "base64" || text.is_none() {
                        crate::client::base64_encode(&bytes)
                    } else {
                        text.unwrap_or_default()
                    };
                    return Ok(pretty(json!({
                        "path": path,
                        "offset": offset,
                        "bytes": bytes.len(),
                        "encoding": if encoding == "base64" || rendered.is_empty() { "base64" } else { "utf8" },
                        "content": rendered,
                    })));
                }
            }
            let max_bytes = args
                .get("max_bytes")
                .and_then(Value::as_u64)
                .unwrap_or(262_144) as usize;
            let encoding = args
                .get("encoding")
                .and_then(Value::as_str)
                .unwrap_or("utf8");
            let (bytes, truncated) = client.fs_read(&path, max_bytes).await?;
            let rendered = match encoding {
                "base64" => crate::client::base64_encode(&bytes),
                _ => match String::from_utf8(bytes.clone()) {
                    Ok(text) => text,
                    Err(_) => {
                        return Ok(pretty(json!({
                            "path": path,
                            "encoding": "base64",
                            "note": "content is not valid UTF-8, returned as base64",
                            "truncated": truncated,
                            "content": crate::client::base64_encode(&bytes),
                        })))
                    }
                },
            };
            Ok(pretty(json!({
                "path": path,
                "encoding": encoding,
                "bytes": bytes.len(),
                "truncated": truncated,
                "content": rendered,
            })))
        }
        "muse_fs_write" => {
            let path = required_str(&args, "path")?;
            let text = required_str(&args, "text")?;
            let append = args.get("append").and_then(Value::as_bool).unwrap_or(false);
            Ok(pretty(
                client.fs_write(&path, text.as_bytes(), append).await?,
            ))
        }
        "muse_fs_upload" => {
            let local = required_str(&args, "local_path")?;
            let remote = required_str(&args, "remote_path")?;
            Ok(pretty(
                client.fs_upload(&PathBuf::from(local), &remote).await?,
            ))
        }
        "muse_fs_delete" => {
            let path = required_str(&args, "path")?;
            let recursive = args
                .get("recursive")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let confirmed = args
                .get("confirm")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !confirmed {
                bail!("deleting workspace files is irreversible; pass confirm=true");
            }
            Ok(pretty(client.fs_delete(&path, recursive).await?))
        }
        "muse_fs_rename" => {
            let source = required_str(&args, "source")?;
            let destination = required_str(&args, "destination")?;
            Ok(pretty(client.fs_rename(&source, &destination).await?))
        }
        "muse_fs_search" => {
            let query = args.get("query").and_then(Value::as_str).unwrap_or("");
            let extensions: Vec<String> = args
                .get("extensions")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            Ok(pretty(client.fs_search(query, &extensions).await?))
        }
        "muse_fs_library" => {
            let preset = required_str(&args, "preset")?;
            Ok(pretty(client.fs_library(&preset).await?))
        }
        "muse_fs_mkdir" => {
            let path = required_str(&args, "path")?;
            let recursive = args
                .get("recursive")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            Ok(pretty(client.fs_mkdir(&path, recursive).await?))
        }
        "muse_fs_download" => {
            let remote = required_str(&args, "remote_path")?;
            let local = required_str(&args, "local_path")?;
            let bytes = client.fs_download(&remote).await?;
            let target = std::path::PathBuf::from(&local);
            if let Some(parent) = target.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)?;
                }
            }
            std::fs::write(&target, &bytes)
                .map_err(|err| exit::local(format!("cannot write {local}: {err}")))?;
            Ok(pretty(json!({
                "remote_path": remote,
                "local_path": local,
                "bytes": bytes.len(),
            })))
        }
        "muse_fs_put" => {
            let local = required_str(&args, "local_path")?;
            let remote = required_str(&args, "remote_path")?;
            Ok(pretty(
                client
                    .fs_upload(&std::path::PathBuf::from(local), &remote)
                    .await?,
            ))
        }
        "muse_raw" => {
            let path = required_str(&args, "path")?;
            let method = args
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or("GET")
                .to_ascii_uppercase();
            let params = args.get("params").cloned().filter(|value| !value.is_null());
            let local = required_str(&args, "local_path")?;
            let timeout = args
                .get("timeout_sec")
                .and_then(Value::as_u64)
                .unwrap_or(600);
            let bytes = client
                .raw_bytes(
                    &method,
                    &path,
                    params,
                    std::time::Duration::from_secs(timeout.max(10)),
                )
                .await?;
            let target = std::path::PathBuf::from(&local);
            if let Some(parent) = target.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)?;
                }
            }
            std::fs::write(&target, &bytes)
                .map_err(|err| exit::local(format!("cannot write {local}: {err}")))?;
            Ok(pretty(json!({
                "method": method,
                "path": path,
                "local_path": local,
                "bytes": bytes.len(),
                "zip": bytes.starts_with(b"PK\x03\x04"),
            })))
        }
        "muse_account_get" => {
            let path = required_str(&args, "path")?;
            guard_account_path(&path)?;
            let http = client.http_mut().await;
            Ok(pretty(http.stefi_get(&path).await?))
        }
        "muse_account_post" => {
            let path = required_str(&args, "path")?;
            guard_account_path(&path)?;
            let body = args.get("body").cloned().unwrap_or_else(|| json!({}));
            let http = client.http_mut().await;
            Ok(pretty(http.stefi_post(&path, body).await?))
        }
        "muse_rpc" => {
            let method = required_str(&args, "method")?;
            let path = required_str(&args, "path")?;
            let params = args.get("params").cloned().filter(|value| !value.is_null());
            let confirmed = args
                .get("confirm")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if is_destructive(&method, &path) && !confirmed {
                bail!(
                    "{} {} can destroy data. Re-run with \"confirm\": true once you are sure \
                     which records it targets.",
                    method.to_ascii_uppercase(),
                    path
                );
            }
            Ok(pretty(client.raw_rpc(&method, &path, params).await?))
        }
        "muse_quota" => {
            let http = client.http_mut().await;
            let payload = http
                .stefi_get("/hatch/subscription?include=agreement,offers")
                .await?;
            drop(http);
            Ok(pretty(payload))
        }
        "muse_usage" => {
            let session_id = args.get("session_id").and_then(Value::as_str);
            let secs = args
                .get("reply_timeout_sec")
                .and_then(Value::as_u64)
                .unwrap_or(180);
            let outcome = client
                .ask_and_wait(
                    "/status",
                    session_id,
                    &[],
                    crate::client::AttachmentKind::File,
                    std::time::Duration::from_secs(secs),
                    std::time::Duration::from_secs(2),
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
                    "/status returned no text; the counters are unavailable",
                ));
            }
            let status = crate::usage::parse_status(&reply);
            let quota = {
                let http = client.http_mut().await;
                let payload = http
                    .stefi_get("/hatch/subscription?include=agreement,offers")
                    .await?;
                crate::usage::Quota::from_subscription(&payload)
            };
            Ok(pretty(crate::usage::to_json(&status, &quota)))
        }
        "muse_slash" => {
            let action = args.get("action").and_then(Value::as_str).unwrap_or("send");
            if action == "list" {
                return Ok(crate::slash::list_text());
            }
            let command = required_str(&args, "command")?;
            let extra: Vec<String> = args
                .get("args")
                .and_then(serde_json::Value::as_array)
                .map(|rows| {
                    rows.iter()
                        .filter_map(|row| row.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let line = crate::slash::build(&command, &extra)?;
            let session_id = args.get("session_id").and_then(Value::as_str);
            let secs = args
                .get("reply_timeout_sec")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(180);
            let outcome = client
                .ask_and_wait(
                    &line,
                    session_id,
                    &[],
                    crate::client::AttachmentKind::File,
                    std::time::Duration::from_secs(secs),
                    std::time::Duration::from_secs(2),
                )
                .await?;
            Ok(pretty(json!({
                "sent": line,
                "session_id": outcome.session_id,
                "sent_message_id": outcome.sent_message_id,
                "reply": outcome.reply.get("display_text").cloned().unwrap_or(serde_json::Value::Null),
            })))
        }
        "muse_goals" => {
            let action = args.get("action").and_then(Value::as_str).unwrap_or("list");
            match action {
                "list" => {
                    let mut path = "/api/goals".to_string();
                    if args
                        .get("include_archived")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                    {
                        path.push_str("?include_archived=true");
                    }
                    Ok(pretty(client.raw_rpc("GET", &path, None).await?))
                }
                "get" => {
                    let id = required_str(&args, "goal_id")?;
                    Ok(pretty(
                        client
                            .raw_rpc("GET", &format!("/api/goals/{id}"), None)
                            .await?,
                    ))
                }
                "create" => {
                    let body = json!({
                        "title": required_str(&args, "title")?,
                        "summary": required_str(&args, "summary")?,
                        "description": required_str(&args, "description")?,
                        "emoji": args.get("emoji").and_then(Value::as_str).unwrap_or("🎯"),
                    });
                    Ok(pretty(
                        client.raw_rpc("POST", "/api/goals", Some(body)).await?,
                    ))
                }
                "update" => {
                    let id = required_str(&args, "goal_id")?;
                    let mut body = serde_json::Map::new();
                    for key in [
                        "title",
                        "summary",
                        "description",
                        "status",
                        "emoji",
                        "momentum",
                    ] {
                        if let Some(value) = args.get(key) {
                            body.insert(key.to_string(), value.clone());
                        }
                    }
                    if body.is_empty() {
                        bail!("update needs at least one of title/summary/description/status/emoji/momentum");
                    }
                    Ok(pretty(
                        client
                            .raw_rpc(
                                "PATCH",
                                &format!("/api/goals/{id}"),
                                Some(Value::Object(body)),
                            )
                            .await?,
                    ))
                }
                "delete" => {
                    let id = required_str(&args, "goal_id")?;
                    if !args
                        .get("confirm")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                    {
                        bail!("deleting {id} is irreversible; re-run with \"confirm\": true");
                    }
                    Ok(pretty(
                        client
                            .raw_rpc("DELETE", &format!("/api/goals/{id}"), None)
                            .await?,
                    ))
                }
                other => {
                    bail!("unknown goal action {other}; expected list/get/create/update/delete")
                }
            }
        }
        "muse_web_api" => {
            let method = required_str(&args, "method")?;
            let path = required_str(&args, "path")?;
            let body = args.get("body").cloned().filter(|value| !value.is_null());
            let csrf = args
                .get("use_csrf")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut http = client.http_mut().await;
            Ok(pretty(http.web_api(&method, &path, body, csrf).await?))
        }
        "muse_session_action" => {
            let action = required_str(&args, "action")?;
            let session_id = required_str(&args, "session_id")?;
            let path = match action.as_str() {
                "rename" => "/api/session/rename",
                "pin" => "/api/session/pin",
                "unpin" => "/api/session/unpin",
                "archive" => "/api/session/archive",
                "unarchive" => "/api/session/unarchive",
                "delete" => "/api/session/delete",
                other => bail!(
                    "unknown session action {other}; expected rename/pin/unpin/archive/unarchive/delete"
                ),
            };

            let mut body = json!({ "session_id": session_id });
            if action != "rename" {
                body["method"] = json!(path);
            }
            if let Some(title) = args.get("title").and_then(Value::as_str) {
                body["title"] = json!(title);
            }
            if action == "rename" && body.get("title").is_none() {
                bail!("rename requires a title");
            }
            if action == "delete"
                && !args
                    .get("confirm")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            {
                bail!("deleting a session is irreversible; re-run with \"confirm\": true");
            }
            Ok(pretty(client.raw_rpc("POST", path, Some(body)).await?))
        }
        "muse_settings" => {
            let action = args.get("action").and_then(Value::as_str).unwrap_or("read");
            match action {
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
                    Ok(pretty(Value::Object(out)))
                }
                "set_tab_order" => {
                    let order = args
                        .get("tab_order")
                        .cloned()
                        .ok_or_else(|| anyhow!("set_tab_order requires `tab_order`"))?;
                    Ok(pretty(
                        client
                            .raw_rpc(
                                "POST",
                                "/api/navigation/tab-order",
                                Some(json!({ "tab_order": order })),
                            )
                            .await?,
                    ))
                }
                "set_voice" => {
                    let voice = args
                        .get("voice_id")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("set_voice requires `voice_id`"))?;
                    Ok(pretty(
                        client
                            .raw_rpc(
                                "POST",
                                "/api/voice/active-voice",
                                Some(json!({ "voice_id": voice })),
                            )
                            .await?,
                    ))
                }
                other => {
                    bail!("unknown settings action {other}; expected read/set_tab_order/set_voice")
                }
            }
        }
        "muse_threads" => {
            let sessions = client.sessions().await?;
            let rows = crate::thread::parse_sessions(&sessions);
            Ok(pretty(crate::thread::summarise(&rows)))
        }
        "muse_thread" => {
            let action = args.get("action").and_then(Value::as_str).unwrap_or("new");
            let name = required_str(&args, "name")?;
            crate::thread::validate_name(&name)?;
            match action {
                "new" => {
                    let opening = args.get("prompt").and_then(Value::as_str);
                    let timeout = args
                        .get("timeout_sec")
                        .and_then(Value::as_u64)
                        .unwrap_or(180);
                    let summary = crate::thread::ensure(
                        client,
                        &name,
                        opening,
                        std::time::Duration::from_secs(timeout.max(5)),
                    )
                    .await?;
                    Ok(pretty(json!({
                        "created": true,
                        "thread": name,
                        "session_id": summary.session_id,
                    })))
                }
                other => {
                    let resolved = crate::thread::resolve(client, Some(&name)).await?;
                    if !resolved.exists {
                        return Err(crate::thread::missing_error(&name));
                    }
                    let session_id = resolved.session_id.expect("named thread has an id");
                    let mut body = json!({ "session_id": session_id });
                    let path = match other {
                        "rename" => {
                            let title = args
                                .get("title")
                                .and_then(Value::as_str)
                                .ok_or_else(|| anyhow!("rename requires a title"))?;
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
                            if !args.get("confirm").and_then(Value::as_bool).unwrap_or(false) {
                                bail!("deleting a thread is irreversible; pass confirm=true");
                            }
                            body["method"] = json!("/api/session/delete");
                            "/api/session/delete"
                        }
                        unknown => bail!(
                            "unknown thread action {unknown}; expected new/rename/pin/unpin/archive/unarchive/delete"
                        ),
                    };
                    Ok(pretty(client.raw_rpc("POST", path, Some(body)).await?))
                }
            }
        }
        other => Err(anyhow!("unknown tool: {other}")),
    }
}

fn guard_account_path(path: &str) -> Result<()> {
    let path_part = path.split(['?', '#']).next().unwrap_or(path);
    let decoded = percent_decode(path_part)
        .ok_or_else(|| anyhow!("account path is not valid percent-encoded UTF-8: {path}"))?;
    if !decoded.starts_with("/hatch/") {
        bail!("account endpoints live under /hatch/; got {path}");
    }
    if decoded.chars().any(|ch| ch.is_control() || ch == '\\') {
        bail!("account endpoint path contains an invalid character: {path}");
    }
    if decoded
        .split('/')
        .any(|segment| segment == "." || segment == "..")
    {
        bail!("account endpoint path must not contain traversal segments: {path}");
    }
    Ok(())
}

pub fn is_destructive(method: &str, path: &str) -> bool {
    let method = method.to_ascii_uppercase();
    if matches!(method.as_str(), "DELETE" | "PUT" | "PATCH") {
        return true;
    }
    if method != "POST" {
        return false;
    }
    let path_part = path.split(['?', '#']).next().unwrap_or(path);
    let decoded = percent_decode(path_part).unwrap_or_else(|| path_part.to_string());
    let normalized = decoded.replace('\\', "/").to_ascii_lowercase();
    ["/delete", "/remove", "/disconnect", "/unlink", "/revoke"]
        .iter()
        .any(|word| normalized.contains(word))
}

fn attachment_kind(args: &Value) -> Result<crate::client::AttachmentKind> {
    use crate::client::AttachmentKind;
    match args.get("attachment_kind").and_then(Value::as_str) {
        None | Some("image") => Ok(AttachmentKind::Image),
        Some("file") => Ok(AttachmentKind::File),
        Some(other) => bail!("attachment_kind must be image or file; got {other}"),
    }
}

fn required_str(args: &Value, key: &str) -> Result<String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| anyhow!("missing required argument `{key}`"))
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return None;
            }
            let high = hex_digit(bytes[index + 1])?;
            let low = hex_digit(bytes[index + 2])?;
            out.push((high << 4) | low);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn key_words(key: &str) -> Vec<String> {
    let chars: Vec<char> = key.chars().collect();
    let mut words = Vec::new();
    let mut current = String::new();
    for (index, ch) in chars.iter().enumerate() {
        if !ch.is_ascii_alphanumeric() {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
            continue;
        }
        if ch.is_ascii_uppercase() && !current.is_empty() {
            let previous_is_lower = index
                .checked_sub(1)
                .and_then(|previous| chars.get(previous))
                .is_some_and(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit());
            let next_is_lower = chars
                .get(index + 1)
                .is_some_and(|ch| ch.is_ascii_lowercase());
            let current_is_upper = current
                .chars()
                .all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit());
            if previous_is_lower || (next_is_lower && current_is_upper) {
                words.push(std::mem::take(&mut current));
            }
        }
        current.push(ch.to_ascii_lowercase());
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

fn is_secret_key(key: &str) -> bool {
    let words = key_words(key);
    let secret_word = words.iter().any(|word| {
        matches!(
            word.as_str(),
            "token"
                | "secret"
                | "password"
                | "passwd"
                | "cookie"
                | "cookies"
                | "csrf"
                | "authorization"
                | "passkey"
                | "credential"
                | "credentials"
                | "apikey"
                | "jwt"
        )
    });
    let secret_pair = words.windows(2).any(|pair| {
        matches!(
            (pair[0].as_str(), pair[1].as_str()),
            ("api", "key") | ("access", "key") | ("private", "key") | ("secret", "key")
        )
    });
    let metadata = words.iter().any(|word| {
        matches!(
            word.as_str(),
            "count"
                | "total"
                | "used"
                | "remaining"
                | "limit"
                | "usage"
                | "balance"
                | "length"
                | "size"
                | "type"
                | "status"
                | "enabled"
                | "eligible"
                | "expires"
                | "expiry"
                | "timestamp"
        )
    });
    (secret_word || secret_pair) && !metadata
}

fn is_secret_query_key(key: &str) -> bool {
    let decoded = percent_decode(key).unwrap_or_else(|| key.to_string());
    if is_secret_key(&decoded) {
        return true;
    }
    matches!(
        decoded.to_ascii_lowercase().as_str(),
        "code" | "sig" | "signature" | "key" | "auth" | "session" | "session_id"
    )
}

fn redact_url_query(text: &str) -> String {
    let Some(question) = text.find('?') else {
        return text.to_string();
    };
    let (head, after_question) = text.split_at(question);
    let after_question = &after_question[1..];
    let (query, fragment) = match after_question.find('#') {
        Some(index) => (&after_question[..index], &after_question[index..]),
        None => (after_question, ""),
    };
    if query.is_empty() {
        return text.to_string();
    }
    let mut changed = false;
    let pairs: Vec<String> = query
        .split('&')
        .map(|pair| {
            let key = pair.split_once('=').map(|(key, _)| key).unwrap_or(pair);
            if is_secret_query_key(key) {
                changed = true;
                format!("{key}=REDACTED")
            } else {
                pair.to_string()
            }
        })
        .collect();
    if !changed {
        return text.to_string();
    }
    format!("{head}?{}{fragment}", pairs.join("&"))
}

fn redact_secret_value(value: Value) -> Value {
    match value {
        Value::String(text) => json!(format!("REDACTED ({} chars)", text.chars().count())),
        _ => json!("REDACTED"),
    }
}

fn redact(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (key, value) in map {
                if is_secret_key(&key) {
                    out.insert(key, redact_secret_value(value));
                } else {
                    out.insert(key, redact(value));
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.into_iter().map(redact).collect()),
        Value::String(text) => Value::String(redact_url_query(&text)),
        other => other,
    }
}

fn pretty(value: Value) -> String {
    render_public(&value)
}

pub fn render_public(value: &Value) -> String {
    let value = redact(value.clone());
    serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string())
}
