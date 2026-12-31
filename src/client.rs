//! High-level Muse client: session lifecycle, chat, and the workspace
//! filesystem exposed by the Hatch VM.
//!
//! Every RPC here was verified against the shipped clients: the Android app
//! (`HatchHttpApi`, `HatchVmRepository`) and the web bundle both drive the same
//! `/chat/*` and `/fs/*` routes over the Noise channel.

use crate::exit;
use crate::http::{Bootstrap, MuseHttp};
use crate::transport::{HatchConnection, Subscription};
use crate::wire::Header;
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Mutex;

pub const CHAT_CAPABILITIES: [&str; 4] = [
    "chat_cancel",
    "delta_stream",
    "custom_reactions",
    "custom_reactions_facebook_thumbs_up_v1",
];

/// Per-request ceiling on the Noise channel.
///
/// Kept below the 60 s every MCP client uses, so a stalled route surfaces here
/// as a named error before the client gives up. Letting the two coincide means
/// the caller always sees a bare "Request timed out" and never learns whether
/// the gateway stalled, the socket died, or authentication broke.
const RPC_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(45);

/// How long `/chat/subscribe` may take to accept a subscription.
///
/// Measured on 2026-12-31: under 0.4s. The ceiling is short because the caller
/// falls back to polling history, and an unanswered attempt holds that up.
const SUBSCRIBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// The ceiling an MCP client applies to one call. A request that outlives this
/// is reported by the client, not by us, and its cause is lost — which is why
/// `RPC_TIMEOUT` must stay strictly below it. Test-only: production code needs
/// the margin, not the number.
#[cfg(test)]
const STRICTEST_CLIENT_TIMEOUT_SECS: u64 = 60;
const UPLOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);

/// Ceiling for `/approvals/batch-decide`.
///
/// One request regardless of batch size, but the sentinel decides each entry in
/// turn: 25 network entries measured 12.8s and 24 hook entries 5.2s, so the
/// 45s default was not always enough, and a batch past it was discarded
/// mid-decide.
///
/// It still stays under the MCP client's 60s ceiling. Raising it further buys
/// nothing: the client would report its own timeout while the sentinel kept
/// deciding, and the caller would never learn how much landed. A batch too
/// large for this window has to be split by the caller, not given more rope.
const BATCH_DECIDE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(55);
pub const UPLOAD_CHUNK_SIZE: usize = 512 * 1024;

/// Most gateway routes answer `{"ok": true, "result": …}`; a few answer the bare
/// payload. Callers only ever want the payload, so the envelope is removed once
/// here instead of at every call site.
fn unwrap_envelope(value: Value) -> Result<Value> {
    let Some(object) = value.as_object() else {
        return Ok(value);
    };
    if object.get("ok").and_then(Value::as_bool) != Some(true) {
        return Ok(value);
    }
    match object.get("result") {
        Some(result) => Ok(result.clone()),
        None => Ok(value),
    }
}

/// How many dials one RPC may spend before the failure is surfaced.
///
/// One extra dial covers the window between "connect" and the request being
/// written. More than that would spin when the gateway is refusing dials.
pub(crate) const RECONNECT_ATTEMPTS: usize = 2;

/// Whether an error means the socket died rather than the route failing.
fn looks_like_a_dead_socket(err: &anyhow::Error) -> bool {
    let text = format!("{err:#}");
    text.contains("Hatch connection is closed")
        || text.contains("Hatch connection closed")
        || text.contains("Connection reset without closing handshake")
        || text.contains("Hatch stream ended without a response")
        || text.contains("Hatch writer task is not running")
}

/// Whether a cached connection may serve another request.
///
/// A `HatchConnection` outlives its socket. When the reader task records a
/// closure the object stays in the cache but every request on it fails, so
/// reusing it turns one dropped socket into permanent failure for the rest of
/// the process. Anything with a recorded reason must be dialled again.
pub(crate) fn is_reusable(closed_reason: Option<&str>) -> bool {
    closed_reason.is_none()
}

/// Whether an error means "the gateway rejected our credential" rather than
/// "this route failed". Matches the measured shapes (HTTP 401 and the
/// `hatchAdmissionInvalidated` / `session_invalid` codes) without swallowing
/// other 4xx responses.
fn looks_like_auth_failure(err: &anyhow::Error) -> bool {
    let text = format!("{err:#}");
    text.contains("HTTP 401")
        || text.contains("hatchAdmissionInvalidated")
        || text.contains("session_invalid")
        || text.contains("Authentication Error")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use anyhow::anyhow;

    fn event(role: &str, message_id: &str, text: &str, status: Option<&str>) -> Value {
        let mut value = json!({
            "event_name": format!("message.{}", role),
            "message_id": message_id,
            "display_text": text,
        });
        if let Some(status) = status {
            value["status"] = json!(status);
        }
        value
    }

    #[test]
    fn finds_the_reply_for_the_submitted_message() {
        let history = json!({
            "chat_events": [
                event("user", "m1", "first", None),
                event("assistant", "a1", "old answer", Some("completed")),
                event("user", "m2", "second", None),
                event("assistant", "a2", "new answer", Some("completed")),
            ]
        });
        let (reply, _) = find_turn_reply(&history, Some("m2")).expect("reply");
        assert_eq!(reply["display_text"], "new answer");
    }

    // Regression: a reply still streaming must not be accepted, otherwise the
    // caller receives a truncated fragment.
    #[test]
    fn ignores_a_streaming_reply() {
        let history = json!({
            "chat_events": [
                event("user", "m1", "prompt", None),
                event("assistant", "a1", "```", Some("streaming")),
            ]
        });
        assert!(find_turn_reply(&history, Some("m1")).is_none());
    }

    // Regression: when the submitted message is older than the history window,
    // the newest assistant event belonged to the previous turn. Returning it
    // produced a stale answer, so the poller must keep waiting instead.
    #[test]
    fn does_not_return_a_previous_turns_reply() {
        let history = json!({
            "chat_events": [
                event("user", "old", "earlier prompt", None),
                event("assistant", "a-old", "earlier answer", Some("completed")),
            ]
        });
        assert!(find_turn_reply(&history, Some("m-new")).is_none());
    }

    // Review finding: a reply that anchors itself by `reply_to_message_id`
    // sits at the anchor index. Skipping anchor+1 stranded exactly the shape
    // the fallback exists for.
    #[test]
    fn a_self_anchored_reply_is_confirmable() {
        let reply = json!({
            "event_name": "message.assistant",
            "message_id": "a1",
            "reply_to_message_id": "m1",
            "display_text": "finished",
        });
        // The submitted user event is NOT in the window: only the reply that
        // anchors to it is. That is the shape where anchor == the reply index.
        let history = json!({ "chat_events": [reply] });
        let (_, text) = fallback_candidate(&history, Some("m1")).expect("candidate");
        assert_eq!(text, "finished");

        // find_turn_reply has to agree, or the two paths disagree about the
        // same history.
        let settled = json!({
            "event_name": "message.assistant",
            "message_id": "a1",
            "reply_to_message_id": "m1",
            "display_text": "finished",
            "status": "completed",
        });
        let history = json!({ "chat_events": [settled] });
        assert!(find_turn_reply(&history, Some("m1")).is_some());
    }

    // Review finding: the gateway has used more than one spelling for "still
    // being generated", and `streaming` can sit on the event itself.
    #[test]
    fn every_observed_streaming_shape_is_vetoed() {
        for bad in [
            json!({"event_name": "message.assistant", "message_id": "a", "display_text": "3", "status": "in_progress"}),
            json!({"event_name": "message.assistant", "message_id": "a", "display_text": "3", "status": "generating"}),
            json!({"event_name": "message.assistant", "message_id": "a", "display_text": "3", "streaming": true}),
            json!({"event_name": "message.assistant", "message_id": "a", "display_text": "3",
                   "payload": {"metadata": {"streaming": true}}}),
        ] {
            assert!(is_streaming_event(&bad), "not vetoed: {bad}");
            let history = json!({"chat_events": [event("user", "m1", "p", None), bad.clone()]});
            assert!(
                fallback_candidate(&history, Some("m1")).is_none(),
                "a streaming event was confirmable: {bad}"
            );
        }
    }

    // Issue #1, first leg: the text-stability fallback must never confirm the
    // previous turn's reply. Before this, a new turn that had not produced an
    // assistant event yet returned the old answer as `replied: true` after
    // roughly two polls.
    #[test]
    fn the_fallback_ignores_a_previous_turns_reply() {
        let history = json!({
            "chat_events": [
                event("user", "m-old", "earlier prompt", None),
                event("assistant", "a-old", "earlier answer", Some("completed")),
            ]
        });
        // The submitted message is not in this window, so nothing here can be
        // attributed to it.
        assert!(fallback_candidate(&history, Some("m-new")).is_none());
        // Without an anchor at all, the same rule applies.
        assert!(fallback_candidate(&history, None).is_none());
    }

    // Issue #1, second leg: a reply that is still streaming goes quiet while
    // tools run, and a short prefix such as "3" then repeats unchanged across
    // polls. That is not a finished answer.
    #[test]
    fn the_fallback_ignores_a_paused_streaming_reply() {
        let history = json!({
            "chat_events": [
                event("user", "m1", "run the tool", None),
                event("assistant", "a1", "3", Some("streaming")),
            ]
        });
        assert!(
            fallback_candidate(&history, Some("m1")).is_none(),
            "a streaming fragment must not be confirmable"
        );

        // The gateway can also express it as payload.metadata.streaming with no
        // status at all, so that shape is covered too.
        let mut streaming = event("assistant", "a1b", "3", None);
        streaming["payload"] = json!({
            "display_text": "3",
            "metadata": { "streaming": true }
        });
        let history = json!({
            "chat_events": [event("user", "m1", "run the tool", None), streaming]
        });
        assert!(fallback_candidate(&history, Some("m1")).is_none());
    }

    // The fallback still has to work when the gateway omits a terminal status:
    // an anchored, non-streaming reply is confirmable.
    #[test]
    fn the_fallback_confirms_an_anchored_unsettled_reply() {
        let history = json!({
            "chat_events": [
                event("user", "m1", "prompt", None),
                event("assistant", "a1", "finished answer", None),
            ]
        });
        let (reply, text) = fallback_candidate(&history, Some("m1")).expect("candidate");
        assert_eq!(text, "finished answer");
        assert_eq!(reply["message_id"], "a1");
    }

    // A settled reply is handled by find_turn_reply; the fallback must not
    // double-report it, or a status-bearing reply would take the unanchored
    // path.
    #[test]
    fn the_fallback_leaves_settled_replies_to_find_turn_reply() {
        let history = json!({
            "chat_events": [
                event("user", "m1", "prompt", None),
                event("assistant", "a1", "answer", Some("completed")),
            ]
        });
        assert!(fallback_candidate(&history, Some("m1")).is_none());
        assert!(find_turn_reply(&history, Some("m1")).is_some());
    }

    #[test]
    fn falls_back_to_newest_reply_without_a_message_id() {
        let history = json!({
            "chat_events": [
                event("assistant", "a1", "one", Some("completed")),
                event("assistant", "a2", "two", Some("completed")),
            ]
        });
        let (reply, _) = find_turn_reply(&history, None).expect("reply");
        assert_eq!(reply["display_text"], "two");
    }

    // Regression: a closed connection used to be cached and handed out again,
    // so every later call in the process failed with "connection is closed"
    // even though a fresh dial would have worked.
    // Regression for the wedge: `connect` used to lock the cache in an `if let`
    // scrutinee and then re-lock inside the block to evict a dead handle. The
    // guard is held until the block ends, so the second lock never returned and
    // the process stalled forever on the first stale connection. The eviction is
    // now a separate step, and this test only completes if no guard outlives it.
    /// A client whose state path lives in a test-only directory, so the device
    /// marker `MuseClient::new` writes lands there instead of in the repo.
    fn scratch_client() -> (MuseClient, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("muse-conn-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("session.json");
        let client = MuseClient::new(path).expect("client");
        (client, dir)
    }

    /// A client that already holds a connection to `url`, so it never bootstraps.
    pub(crate) async fn connected_client(url: &str) -> (Arc<MuseClient>, std::path::PathBuf) {
        let (client, dir) = scratch_client();
        let connection = HatchConnection::connect(url, "en").await.expect("dial");
        *client.connection.lock().await = Some(Arc::new(connection));
        (Arc::new(client), dir)
    }

    #[tokio::test]
    async fn evicting_a_dead_connection_does_not_deadlock() {
        let (client, dir) = scratch_client();
        let dead = Arc::new(crate::transport::HatchConnection::detached());
        dead.close().await;
        *client.connection.lock().await = Some(dead.clone());

        let waited =
            tokio::time::timeout(std::time::Duration::from_secs(2), client.reusable_cached()).await;
        let result = waited.expect("eviction must not wait on a guard it already holds");
        assert!(result.is_none(), "a dead handle must not be handed back");
        assert!(
            client.connection.lock().await.is_none(),
            "the dead handle must be evicted from the cache"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_live_connection_is_handed_back_unchanged() {
        let (client, dir) = scratch_client();
        let live = Arc::new(crate::transport::HatchConnection::detached());
        *client.connection.lock().await = Some(live.clone());
        let reused = client.reusable_cached().await.expect("live handle");
        assert!(
            Arc::ptr_eq(&reused, &live),
            "the cached handle must be reused"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    // The batch ceiling was set to 150s once, which put it above the client's
    // own limit: the caller then sees the client's timeout and never learns how
    // much of the batch landed.
    #[test]
    fn the_batch_decide_timeout_also_fits_under_the_client() {
        assert!(
            BATCH_DECIDE_TIMEOUT.as_secs() < STRICTEST_CLIENT_TIMEOUT_SECS,
            "BATCH_DECIDE_TIMEOUT {}s must stay under the client ceiling {}s",
            BATCH_DECIDE_TIMEOUT.as_secs(),
            STRICTEST_CLIENT_TIMEOUT_SECS
        );
        // A separate ceiling is only worth having if it is actually larger.
        assert!(
            BATCH_DECIDE_TIMEOUT > RPC_TIMEOUT,
            "batch decide should be allowed longer than an ordinary route"
        );
    }

    #[test]
    fn the_request_timeout_fires_before_the_client_gives_up() {
        assert!(
            RPC_TIMEOUT.as_secs() < STRICTEST_CLIENT_TIMEOUT_SECS,
            "RPC_TIMEOUT {}s must stay under the strictest client timeout {}s",
            RPC_TIMEOUT.as_secs(),
            STRICTEST_CLIENT_TIMEOUT_SECS
        );
        // Bounded on both sides: a ceiling far below the client's would reject
        // legitimate slow routes, so "smaller is better" is the wrong reading.
        assert!(
            RPC_TIMEOUT.as_secs() >= 30,
            "RPC_TIMEOUT {}s is short enough to fail real routes",
            RPC_TIMEOUT.as_secs()
        );
    }

    #[test]
    fn a_closed_connection_is_not_reusable() {
        assert!(is_reusable(None), "a live socket can serve another request");
        assert!(
            !is_reusable(Some(
                "WebSocket protocol error: Connection reset without closing handshake"
            )),
            "a socket that died must be dialled again"
        );
        assert!(!is_reusable(Some("any other reason")));
    }

    // A closed handle must be replaced, and the replacement must not loop.
    #[test]
    fn reconnect_is_bounded() {
        assert!(RECONNECT_ATTEMPTS >= 1, "at least one fresh dial is needed");
        assert!(RECONNECT_ATTEMPTS <= 3, "more than three dials is a spin");
    }

    #[test]
    fn dead_socket_detection_matches_measured_shapes() {
        let closed = anyhow::Error::msg(
            "Hatch connection is closed: WebSocket protocol error: Connection reset without closing handshake",
        );
        assert!(looks_like_a_dead_socket(&closed));
        let mid = anyhow::Error::msg("Hatch connection closed during GET /api/identity: done");
        assert!(looks_like_a_dead_socket(&mid));
        let timeout = anyhow::Error::msg("Hatch RPC GET /x timed out after 30s");
        assert!(!looks_like_a_dead_socket(&timeout));
        let not_found = anyhow::Error::msg("Hatch RPC returned HTTP 404: path not found");
        assert!(!looks_like_a_dead_socket(&not_found));
    }

    #[test]
    fn auth_failure_detection_matches_measured_shapes() {
        let unauthorized = anyhow!("Hatch RPC returned HTTP 401: Unauthorized");
        assert!(looks_like_auth_failure(&unauthorized));
        // `anyhow!` treats braces as format specifiers, so build it via Display.
        let invalidated = anyhow::Error::msg(r#"{"type":"hatchAdmissionInvalidated"}"#);
        assert!(looks_like_auth_failure(&invalidated));
        let not_found = anyhow!("Hatch RPC returned HTTP 404: path not found");
        assert!(!looks_like_auth_failure(&not_found));
        let bad_request = anyhow!("HTTP 400: invalid_params");
        assert!(!looks_like_auth_failure(&bad_request));
    }

    #[test]
    fn envelope_unwrap_keeps_plain_payloads() {
        let wrapped = json!({"ok": true, "result": {"sessions": []}});
        assert_eq!(
            unwrap_envelope(wrapped).expect("unwrap")["sessions"],
            json!([])
        );

        let plain = json!({"sessions": []});
        assert_eq!(
            unwrap_envelope(plain).expect("plain")["sessions"],
            json!([])
        );

        let failed = json!({"ok": false, "error": {"code": "x"}});
        assert_eq!(unwrap_envelope(failed).expect("error")["ok"], json!(false));
    }

    #[test]
    fn gateway_path_normalisation_rebases_absolute_paths() {
        assert_eq!(normalize_gateway_path("AGENTS.md"), "AGENTS.md");
        assert_eq!(normalize_gateway_path("/AGENTS.md"), "AGENTS.md");
        // A leading `.` segment stays as-is; the gateway treats it as a name.
        assert_eq!(normalize_gateway_path(r".\x\y"), "./x/y");
        assert_eq!(
            normalize_gateway_path("/workspace/notes/a.md"),
            "workspace/notes/a.md"
        );
        assert_eq!(normalize_gateway_path("home/user/notes/a.md"), "notes/a.md");
        assert_eq!(normalize_gateway_path("file:///x/y.txt"), "x/y.txt");
        assert_eq!(normalize_gateway_path("a.txt?x=1#f"), "a.txt");
        assert_eq!(normalize_gateway_path(""), "");
    }

    #[test]
    fn mime_is_mapped_by_extension() {
        use std::path::PathBuf;
        assert_eq!(mime_for(&PathBuf::from("a.png")), "image/png");
        assert_eq!(mime_for(&PathBuf::from("a.JPG")), "image/jpeg");
        assert_eq!(mime_for(&PathBuf::from("a.pdf")), "application/pdf");
        assert_eq!(mime_for(&PathBuf::from("a.md")), "text/plain");
        assert_eq!(
            mime_for(&PathBuf::from("a.zzz")),
            "application/octet-stream"
        );
        assert_eq!(
            mime_for(&PathBuf::from("noext")),
            "application/octet-stream"
        );
    }

    #[test]
    fn an_image_flag_refuses_a_non_image() {
        let dir = std::env::temp_dir().join("muse-mime-test");
        std::fs::create_dir_all(&dir).expect("temp dir");
        let txt = dir.join("note.txt");
        std::fs::write(&txt, b"body").expect("write");
        let outcome = attachment_item(&txt, AttachmentKind::Image);
        let _ = std::fs::remove_dir_all(&dir);
        let message = format!("{}", outcome.expect_err("not an image"));
        assert!(message.contains("not an image"), "got: {message}");
        assert!(
            message.contains("--file"),
            "the fix should be named: {message}"
        );
    }

    #[test]
    fn a_file_flag_accepts_any_extension() {
        let dir = std::env::temp_dir().join("muse-mime-test-file");
        std::fs::create_dir_all(&dir).expect("temp dir");
        let bin = dir.join("blob.zzz");
        std::fs::write(&bin, b"body").expect("write");
        let item = attachment_item(&bin, AttachmentKind::File).expect("file item");
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(item["type"], "file");
        assert_eq!(item["mime_type"], "application/octet-stream");
        assert_eq!(item["filename"], "blob.zzz");
    }

    #[test]
    fn attachment_limits_are_enforced() {
        assert!(
            IMAGE_LIMIT < FILE_LIMIT,
            "files should allow more than images"
        );
        let dir = std::env::temp_dir().join("muse-mime-test-big");
        std::fs::create_dir_all(&dir).expect("temp dir");
        let big = dir.join("big.png");
        // One byte over the image limit, valid-looking extension only.
        std::fs::write(&big, vec![0u8; IMAGE_LIMIT + 1]).expect("write");
        let outcome = attachment_item(&big, AttachmentKind::Image);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(outcome.is_err(), "an oversized image must be refused");
    }

    #[test]
    fn base64_round_trip() {
        let bytes = b"binary\x00payload";
        let encoded = base64_encode(bytes);
        let decoded = base64_decode(&encoded).expect("decode");
        assert_eq!(decoded, bytes);
        assert!(base64_decode("not base64!").is_err());
    }

    #[test]
    fn a_reply_with_a_terminal_status_is_finished_at_once() {
        for status in ["completed", "failed", "error"] {
            let reply = json!({ "event_name": "message.assistant", "status": status });
            assert!(is_finished(&reply, std::time::Duration::ZERO), "{status}");
        }
    }

    #[test]
    fn a_reply_without_a_known_status_is_finished_once_it_stops_changing() {
        for reply in [
            json!({ "event_name": "message.assistant" }),
            json!({ "event_name": "message.assistant", "status": "queued" }),
        ] {
            assert!(
                !is_finished(&reply, std::time::Duration::from_secs(2)),
                "{reply}"
            );
            assert!(is_finished(&reply, SETTLE_TIME), "{reply}");
        }
    }

    #[test]
    fn a_streaming_reply_is_not_finished_however_long_it_pauses() {
        let reply = json!({ "event_name": "message.assistant", "status": "streaming" });
        assert!(!is_finished(&reply, std::time::Duration::from_secs(600)));
    }

    #[test]
    fn a_user_message_needs_no_status() {
        let message = json!({ "event_name": "message.user" });
        assert!(is_finished(&message, std::time::Duration::ZERO));
    }

    #[test]
    fn a_first_record_that_reports_a_failure_refuses_the_subscription() {
        for first in [json!({ "status": "error" }), json!({ "ok": false })] {
            assert!(check_subscribed(&first).is_err(), "{first}");
        }
    }

    // `status: "ok"` is what the gateway sends. A record that says nothing about
    // the outcome is no reason to give up the subscription.
    #[test]
    fn a_first_record_without_a_failure_is_accepted() {
        for first in [json!({ "status": "ok" }), json!({ "event": "res" })] {
            assert!(check_subscribed(&first).is_ok(), "{first}");
        }
    }

    #[test]
    fn a_new_message_triggers_a_history_read() {
        for name in ["message.user", "delta.message_done", "sessions.updated"] {
            assert!(may_add_history(&json!({ "event": name })), "{name}");
        }
    }

    #[test]
    fn an_unknown_event_triggers_a_history_read() {
        assert!(may_add_history(&json!({ "event": "message.reaction" })));
        assert!(may_add_history(&json!({ "seq": 7 })));
    }

    #[test]
    fn an_unfinished_reply_triggers_no_history_read() {
        for name in ["delta.message_start", "delta.text_append", "agent.status"] {
            for key in ["event", "event_name", "type"] {
                assert!(!may_add_history(&json!({ key: name })), "{key} {name}");
            }
        }
    }
}

/// `status` of an event, from the event or from `payload`.
fn event_status(event: &Value) -> Option<&str> {
    event.get("status").and_then(Value::as_str).or_else(|| {
        event
            .get("payload")
            .and_then(|payload| payload.get("status"))
            .and_then(Value::as_str)
    })
}

/// Whether the gateway marks this event as still being generated.
///
/// A streaming event is deliberately excluded from the text-stability fallback:
/// its text goes quiet for seconds at a time while tools run, and two identical
/// polls of a one-character prefix look exactly like a finished short answer.
/// That is how a fragment such as `"3"` was returned as a complete reply.
pub(crate) fn is_streaming_event(event: &Value) -> bool {
    // Status spellings the gateway has been observed to use for "not finished".
    // Anything not in this list falls through to the metadata check rather than
    // being treated as settled: this function is a veto, and a false negative
    // here is the "3" defect again.
    if matches!(
        event_status(event),
        Some("streaming") | Some("in_progress") | Some("generating")
    ) {
        return true;
    }
    // `streaming` can sit on the event or inside `payload.metadata`; both were
    // seen in recorded payloads, and checking one of them misses the other.
    let flag = |at: Option<&Value>| at.and_then(Value::as_bool);
    let on_event = flag(event.get("streaming"));
    let on_metadata = flag(
        event
            .get("payload")
            .and_then(|payload| payload.get("metadata"))
            .and_then(|metadata| metadata.get("streaming")),
    );
    on_event == Some(true) || on_metadata == Some(true)
}

pub(crate) fn is_reply(event: &Value) -> bool {
    event
        .get("event_name")
        .and_then(Value::as_str)
        .is_some_and(|name| name.starts_with("message.assistant"))
}

/// Whether `status` says that the event is final.
///
/// Only an explicit terminal value counts: the very first delta of a streaming
/// reply has no `status` yet, and accepting it returns a truncated answer
/// (observed: a bare ``` fence instead of the command output).
fn is_settled(event: &Value) -> bool {
    matches!(
        event_status(event),
        Some("completed") | Some("failed") | Some("error")
    )
}

/// How long a reply without a known `status` must stay the same before it counts
/// as finished. Its text can pause while a tool runs, so this is a guess: too
/// short prints a fragment, and too long only delays the reply.
const SETTLE_TIME: std::time::Duration = std::time::Duration::from_secs(5);

/// Whether an event from history can be printed, given how long it has been
/// read without a change.
pub(crate) fn is_finished(event: &Value, unchanged_for: std::time::Duration) -> bool {
    if is_streaming_event(event) {
        return false;
    }
    // The first fragment of a reply has no `status` yet, but a finished reply
    // can lack one too. A status that is not known may mean either.
    !is_reply(event) || is_settled(event) || unchanged_for >= SETTLE_TIME
}

/// Fail if the first record of a subscription is not a success. The gateway sent
/// `status: "ok"` on 2026-12-31. What a refusal looks like was not measured, so
/// the `ok` field of the other routes is honoured too.
fn check_subscribed(first: &Value) -> Result<()> {
    let refused = first.get("ok").and_then(Value::as_bool) == Some(false)
        || event_status(first).is_some_and(|status| status != "ok");
    if refused {
        return Err(exit::api(format!(
            "/chat/subscribe refused: {}",
            crate::tools::render_public(first)
        )));
    }
    Ok(())
}

/// Whether a live event can mean that history has something new to print.
///
/// An unknown event counts. Reading once too often costs a request, while
/// ignoring the wrong event delays the message until the next `--interval`.
pub(crate) fn may_add_history(record: &Value) -> bool {
    // Which key carries the name in a live event was not recorded, so each likely
    // spelling is tried. A name that is not found would turn every fragment of a
    // reply into a history read.
    let name = ["event", "event_name", "type"]
        .iter()
        .find_map(|key| record.get(key)?.as_str());
    match name {
        // These add no finished entry. `delta.message_done` follows them.
        Some("agent.status" | "delta.message_start" | "delta.text_append") => false,
        _ => true,
    }
}

/// The only event the text-stability fallback may confirm.
///
/// Two conditions, both from the reported defect:
///
/// - it must come strictly after the event the submission produced. Without the
///   anchor in this window there is no way to prove any event belongs to this
///   turn, and the newest assistant event is then the previous turn's answer.
/// - it must not be streaming. A paused fragment is not a finished reply.
///
/// Returns the event and its text so the caller can compare text across polls.
fn fallback_candidate(history: &Value, sent_message_id: Option<&str>) -> Option<(Value, String)> {
    let sent = sent_message_id?;
    let events = history
        .get("chat_events")
        .and_then(Value::as_array)
        .or_else(|| history.get("result")?.get("chat_events")?.as_array())?;
    let anchor = events.iter().position(|event| {
        event.get("message_id").and_then(Value::as_str) == Some(sent)
            || event.get("reply_to_message_id").and_then(Value::as_str) == Some(sent)
    })?;
    // A reply that anchors itself (its `reply_to_message_id` is the submitted
    // id) sits AT the anchor index, not after it. Skipping it stranded exactly
    // the shape this fallback exists for: a finished reply with no terminal
    // status.
    let first_candidate = if is_reply(&events[anchor]) {
        anchor
    } else {
        anchor + 1
    };
    let text_of = |event: &Value| {
        event
            .get("display_text")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                event
                    .get("payload")
                    .and_then(|payload| payload.get("display_text"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_default()
    };
    for event in events.iter().skip(first_candidate).rev() {
        if !is_reply(event) || is_settled(event) || is_streaming_event(event) {
            continue;
        }
        return Some((event.clone(), text_of(event)));
    }
    None
}

pub struct MuseClient {
    pub http: Mutex<MuseHttp>,
    connection: Mutex<Option<Arc<HatchConnection>>>,
    bootstrap: Mutex<Option<Bootstrap>>,
    device_id: String,
    state_path: PathBuf,
}

/// The vm_id carried by a bootstrap that is in hand.
fn bootstrap_vm_id_from(bootstrap: &Bootstrap) -> Option<String> {
    let id = bootstrap.vm_id();
    if id.trim().is_empty() {
        None
    } else {
        Some(id)
    }
}

/// The last `count` entries, for error text that would otherwise be a wall.
fn tail(items: &[String], count: usize) -> Vec<String> {
    let start = items.len().saturating_sub(count);
    items[start..].to_vec()
}

/// Result of one prompt round-trip: the gateway acknowledgement plus the
/// assistant reply recovered from history.
pub struct AskOutcome {
    pub session_id: String,
    pub sent_message_id: Option<String>,
    pub reply: Value,
    #[allow(dead_code)]
    pub echoed_input: Value,
    pub events: Vec<Value>,
    pub history: Option<Value>,
}

/// Find the assistant event answering `sent_message_id`.
///
/// History is ordered oldest-first. A streaming reply appears as soon as its
/// first delta lands, carrying `status: "streaming"` and a partial
/// `display_text`; accepting it would return a truncated answer (observed:
/// a bare ` ``` ` fence instead of the command output). Only a reply whose
/// status is terminal counts.
fn find_turn_reply(history: &Value, sent_message_id: Option<&str>) -> Option<(Value, Value)> {
    let events = history
        .get("chat_events")
        .and_then(Value::as_array)
        .or_else(|| history.get("result")?.get("chat_events")?.as_array())?;

    let text_of = |event: &Value| {
        event
            .get("display_text")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                event
                    .get("payload")
                    .and_then(|payload| payload.get("display_text"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_default()
    };
    let is_ready =
        |event: &Value| is_reply(event) && is_settled(event) && !text_of(event).is_empty();

    if let Some(sent) = sent_message_id {
        let anchor = events.iter().position(|event| {
            event.get("message_id").and_then(Value::as_str) == Some(sent)
                || event.get("reply_to_message_id").and_then(Value::as_str) == Some(sent)
        });
        let Some(index) = anchor else {
            // The submitted message is not in this window yet. Falling back to
            // "the newest assistant reply" here returned the previous turn's
            // answer, so report "not yet" and let the caller keep polling.
            return None;
        };
        let input = events[index].clone();
        // An assistant event at the anchor index is itself a candidate: it
        // anchors by `reply_to_message_id`, so the reply IS the anchor.
        let start = if is_reply(&events[index]) {
            index
        } else {
            index + 1
        };
        for event in events.iter().skip(start) {
            if is_ready(event) {
                return Some((event.clone(), input));
            }
        }
        return None;
    }

    let reply = events.iter().rev().find(|event| is_ready(event))?;
    Some((reply.clone(), Value::Null))
}

impl MuseClient {
    pub fn new(state_path: PathBuf) -> Result<Self> {
        let http = MuseHttp::new(state_path.clone())?;
        let device_id = load_or_create_device_id(&state_path);
        Ok(Self {
            http: Mutex::new(http),
            connection: Mutex::new(None),
            bootstrap: Mutex::new(None),
            device_id,
            state_path,
        })
    }

    pub fn state_path(&self) -> &Path {
        &self.state_path
    }

    pub async fn http_mut(&self) -> tokio::sync::MutexGuard<'_, MuseHttp> {
        self.http.lock().await
    }

    /// Open (or reuse) the Noise connection.
    ///
    /// A cached connection is only reusable while its socket is alive. Once the
    /// reader task records a closure, every request against it fails with
    /// "connection is closed" and never recovers, because nothing reconnects:
    /// the reuse check has to throw the dead handle away and dial again.
    pub async fn connect(&self) -> Result<Arc<HatchConnection>> {
        if let Some(existing) = self.reusable_cached().await {
            return Ok(existing);
        }
        let mut http = self.http.lock().await;
        let bootstrap = http.bootstrap().await?;
        let bootstrap = http.hatch_token(&bootstrap).await?;
        let candidates = bootstrap.websocket_candidates();
        drop(http);

        // Dial every candidate, then once more after a short pause. A dial can
        // fail transiently (measured: the same shared ingress refused, then
        // accepted five seconds later), and a caller has no way to tell that
        // apart from "the VM is down".
        //
        // The candidates are logged with their host redacted: the URL carries a
        // credential in its query, and the failure text is surfaced in MCP
        // responses, which are conversation.
        tracing::debug!(
            target: "muse_mcp::noise",
            candidates = candidates.len(),
            "dialling Hatch candidates"
        );
        const ROUNDS: usize = 2;
        let rounds = ROUNDS;
        // Keep every round's failures: clearing them left the error text
        // describing one round as if it were the whole attempt.
        let mut failures: Vec<String> = Vec::new();
        for round in 0..ROUNDS {
            if round > 0 {
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
            for url in &candidates {
                match HatchConnection::connect(url, &bootstrap.locale).await {
                    Ok(connection) => {
                        let connection = Arc::new(connection);
                        *self.bootstrap.lock().await = Some(bootstrap);
                        *self.connection.lock().await = Some(connection.clone());
                        return Ok(connection);
                    }
                    // `{:#}` keeps the cause chain: a dial that failed because
                    // a proxy refused the CONNECT is otherwise indistinguishable
                    // from one where nothing was listening.
                    Err(err) => failures.push(format!("{err:#}")),
                }
            }
        }
        // Every candidate refused. The VM may simply be asleep — that is the
        // difference between "this client is broken" and "nothing was listening
        // yet", and only the gateway knows. Wake it once, then poll the dial for
        // a bounded window instead of a single fixed pause: a cold start takes
        // as long as it takes, and a hard-coded sleep either wastes time or lies.
        //
        // The vm_id comes from THIS call's bootstrap. Storing it first would be
        // an easy fix, but the field is only written on a successful dial, so
        // reading it back here was always `None` and the wake never happened.
        let Some(vm_id) = bootstrap_vm_id_from(&bootstrap) else {
            return Err(exit::network(format!(
                "no Hatch gateway accepted the connection after {rounds} rounds, and the \
                 bootstrap exposed no vm_id to wake: {}",
                failures.join(" | ")
            )));
        };

        // Bound the wake call: it is an ordinary HTTP request, and a hung one
        // must not eat the caller's whole budget on top of the dial failures
        // that brought us here.
        let woken = {
            let mut http = self.http.lock().await;
            match tokio::time::timeout(std::time::Duration::from_secs(10), http.wake_vm(&vm_id))
                .await
            {
                Ok(result) => result,
                Err(_) => Err(exit::network("the wake request did not answer within 10s")),
            }
        };
        let wake_error = woken.err().map(|err| err.to_string());

        // Poll the dial while the VM comes up, for at most 20s. This whole
        // call can still exceed a client's own timeout (two dial rounds, then
        // the wake, then this window), so the bound limits the damage rather
        // than guaranteeing the caller sees our message.
        let wake_deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let mut attempts = 0usize;
        let mut wake_failures: Vec<String> = Vec::new();
        while std::time::Instant::now() < wake_deadline {
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            for url in &candidates {
                attempts += 1;
                match HatchConnection::connect(url, &bootstrap.locale).await {
                    Ok(connection) => {
                        let connection = Arc::new(connection);
                        *self.bootstrap.lock().await = Some(bootstrap);
                        *self.connection.lock().await = Some(connection.clone());
                        tracing::info!(
                            target: "muse_mcp::noise",
                            attempts,
                            "connected after waking the VM"
                        );
                        return Ok(connection);
                    }
                    Err(err) => wake_failures.push(format!("{err:#}")),
                }
            }
        }

        // Distinguish the two outcomes the caller can act on. Only the wake
        // result is known here; whether the VM was asleep is not, so the text
        // says what was observed rather than what caused it.
        match wake_error {
            None => Err(exit::network(format!(
                "the wake request was accepted but no Hatch gateway answered within 20s \
                 ({} dial attempts after {rounds} rounds). Dial failures: {}",
                attempts,
                tail(&wake_failures, 3).join(" | ")
            ))),
            Some(wake_error) => Err(exit::network(format!(
                "no Hatch gateway accepted the connection after {rounds} rounds and the wake \
                 request failed: {wake_error}. Dial failures: {}",
                failures.join(" | ")
            ))),
        }
    }

    /// The cached connection if it can still serve a request, otherwise `None`.
    ///
    /// Every lock is released before the answer is acted on. Locking in an
    /// `if let` scrutinee keeps the guard alive for the whole block, and the
    /// block has to re-lock to evict the dead handle: that is a self-deadlock,
    /// taken exactly when a socket has died, so the process stalls on the first
    /// stale connection and never recovers.
    async fn reusable_cached(&self) -> Option<Arc<HatchConnection>> {
        let cached = { self.connection.lock().await.clone() };
        let existing = cached?;
        if is_reusable(existing.closed_reason().await.as_deref()) {
            return Some(existing);
        }
        // Resolve the reason before logging: an await inside the macro's
        // argument list keeps its `Arguments` alive across the await, which
        // makes the enclosing future non-Send and unspawnable.
        let reason = existing.closed_reason().await;
        tracing::info!(
            target: "muse_mcp::noise",
            reason = ?reason,
            "dropping a closed Hatch connection and reconnecting"
        );
        // Evict only the handle that was judged dead. Another task can finish
        // a dial and install a healthy socket while `closed_reason()` awaited,
        // and an unconditional take would remove and close that fresh one: a
        // socket this task never inspected, whose in-flight streams then abort.
        let taken = { self.connection.lock().await.take() };
        match taken {
            Some(taken) if Arc::ptr_eq(&taken, &existing) => taken.close().await,
            // Someone else replaced it (or removed it) in the meantime. Put a
            // live handle back rather than stranding the caller with no cache.
            Some(other) => {
                if is_reusable(other.closed_reason().await.as_deref()) {
                    let mut slot = self.connection.lock().await;
                    if slot.is_none() {
                        *slot = Some(other);
                    }
                } else {
                    other.close().await;
                }
            }
            None => {}
        }
        None
    }

    pub async fn disconnect(&self) {
        let dropped = { self.connection.lock().await.take() };
        if let Some(connection) = dropped {
            connection.close().await;
            // Report the closure for a process that is already dead: the HTTP
            // side keeps answering, so silence here reads as "healthy" when the
            // only broken half is the one nobody can see.
            tracing::info!(
                target: "muse_mcp::noise",
                "closed the Hatch connection"
            );
        }
    }

    async fn rpc(&self, method: &str, path: &str, params: Option<Value>) -> Result<Value> {
        // A socket can die between "connect" and the request being written.
        // `connect` already replaces a handle it knows is closed, but the
        // closure can land afterwards, so one fresh dial covers the remaining
        // window. The budget stays at one to avoid spinning.
        let mut attempt = 0usize;
        loop {
            attempt += 1;
            match self.rpc_once(method, path, params.clone()).await {
                Ok(value) => return Ok(value),
                Err(err) if looks_like_a_dead_socket(&err) && attempt < RECONNECT_ATTEMPTS => {
                    tracing::info!(
                        target: "muse_mcp::noise",
                        path,
                        attempt,
                        "socket died mid-request; dialling again"
                    );
                    self.disconnect().await;
                }
                Err(err) => return self.recover_and_retry(err, method, path, params).await,
            }
        }
    }

    /// Handle a failure the retry loop gave up on: refresh a credential, or
    /// surface the error unchanged.
    async fn recover_and_retry(
        &self,
        err: anyhow::Error,
        method: &str,
        path: &str,
        params: Option<Value>,
    ) -> Result<Value> {
        if !looks_like_auth_failure(&err) {
            return Err(err);
        }
        // A cached abra token expires while the browser cookies stay valid.
        // Re-running auth_check re-issues it without another OTP, so the caller
        // only sees the retry when that fails too.
        let recovered = {
            let mut http = self.http.lock().await;
            http.auth_check()
                .await
                .map(|check| check.get("ok").and_then(Value::as_bool).unwrap_or(false))
        };
        match recovered {
            Ok(true) => {
                tracing::info!(
                    target: "muse_mcp::auth",
                    "recovered an expired gateway credential via auth_check"
                );
                self.disconnect().await;
                self.rpc_once(method, path, params).await
            }
            Ok(false) => Err(exit::auth(format!(
                "401 and the stored session no longer validates; run `muse login`: {err:#}"
            ))),
            Err(recover_err) => Err(exit::auth(format!(
                "401 and the credential refresh failed: {recover_err:#}; {err:#}"
            ))),
        }
    }

    /// One attempt with no recovery, so the retry path cannot loop.
    async fn rpc_once(&self, method: &str, path: &str, params: Option<Value>) -> Result<Value> {
        let connection = self.connect().await?;
        let response = connection
            .request(method, path, params, 0, RPC_TIMEOUT)
            .await?;
        let response = response.ensure_ok()?;
        if !response.is_json() {
            return Err(exit::api(format!(
                "{path} returned {} bytes of binary data; use `muse fs get` or `muse raw`",
                response.body.len()
            )));
        }
        let value = response.json()?;
        Ok(unwrap_envelope(value)?)
    }

    /// Raw bytes from any gateway route. Used by `/fs/raw/*`, `/fs/export`, and
    /// media handles whose response is not JSON.
    #[allow(dead_code)]
    pub async fn raw_bytes(
        &self,
        method: &str,
        path: &str,
        params: Option<Value>,
        timeout: std::time::Duration,
    ) -> Result<Vec<u8>> {
        let connection = self.connect().await?;
        let response = connection
            .request(method, path, params, 0, timeout)
            .await?
            .ensure_ok()?;
        Ok(response.body)
    }

    /// Pending and recently decided approvals.
    ///
    /// These live on the sentinel service, not the daemon: every `/approvals`
    /// route returns 404 on the daemon (measured), and 200 on service 1.
    pub async fn approvals(&self) -> Result<Value> {
        self.raw_rpc_on("GET", "/approvals", None, crate::wire::SERVICE_SENTINEL)
            .await
    }

    /// Decide one or more approvals in a single request.
    ///
    /// `decisions` is a list of `{"approval_id": ..., "decision": ...}` objects.
    /// `decision` takes the lowercase enum the client sends (measured from the
    /// serializer): allow_once, allow_session, allow_today, allow_always,
    /// auto_allow, deny, deny_always. The server rejects camelCase with
    /// "missing field `approval_id`".
    pub async fn decide_approvals(&self, decisions: Value) -> Result<Value> {
        // A batch is one sentinel round trip no matter how many ids it carries,
        // and the sentinel serialises each decision behind the others: 51 entries
        // measured past RPC_TIMEOUT and the whole call was discarded while
        // part-deciding. Bulk decisions get their own, longer ceiling.
        let connection = self.connect().await?;
        let response = connection
            .request(
                "POST",
                "/approvals/batch-decide",
                Some(json!({ "decisions": decisions })),
                crate::wire::SERVICE_SENTINEL,
                BATCH_DECIDE_TIMEOUT,
            )
            .await?;
        let response = response.ensure_ok()?;
        if !response.is_json() {
            return Err(exit::api(format!(
                "/approvals/batch-decide returned {} bytes of binary data",
                response.body.len()
            )));
        }
        let value = response.json()?;
        unwrap_envelope(value)
    }

    pub async fn ping(&self) -> Result<Value> {
        self.rpc("POST", "/api/ping", Some(json!({}))).await
    }

    pub async fn model(&self) -> Result<Value> {
        self.rpc("GET", "/model", None).await
    }

    /// Peers this Muse is connected to — the network the app shows as other
    /// Muses, with each relationship's status and trust preset.
    pub async fn peers(&self) -> Result<Value> {
        self.rpc("GET", "/api/peers", None).await
    }

    pub async fn peers_inbox(&self) -> Result<Value> {
        self.rpc("GET", "/api/peers/inbox", None).await
    }

    pub async fn peers_invites(&self) -> Result<Value> {
        self.rpc("GET", "/api/peers/invites", None).await
    }

    /// Send a clip to a peer. This changes a relationship, so the caller must
    /// have confirmed it before this is reached.
    pub async fn peer_pair_clip(&self, muse_id: &str, clip_id: &str) -> Result<Value> {
        let path = format!(
            "/api/peers/{}/pair-clip/{}",
            urlencode_path(muse_id),
            urlencode_path(clip_id)
        );
        self.rpc("POST", &path, Some(json!({}))).await
    }

    /// Destination search. The result refs are what `experiences details` and
    /// `experiences availability` take, so this is the entry point of the flow.
    pub async fn experiences_search(&self, query: &str) -> Result<Value> {
        let path = format!("/api/search/destinations?query={}", urlencode_query(query));
        self.rpc("GET", &path, None).await
    }

    /// Details for one search result. The route rejects either reference on its
    /// own, so both are required: the search it belongs to, and the result.
    pub async fn experiences_details(&self, search_ref: &str, result_ref: &str) -> Result<Value> {
        let path = format!(
            "/api/experiences/details?search_ref={}&result_ref={}",
            urlencode_query(search_ref),
            urlencode_query(result_ref)
        );
        self.rpc("GET", &path, None).await
    }

    pub async fn experiences_availability(&self, options_ref: &str) -> Result<Value> {
        let path = format!(
            "/api/experiences/availability?options_ref={}",
            urlencode_query(options_ref)
        );
        self.rpc("GET", &path, None).await
    }

    /// Whether this account may use the Muse Charm avatar assets.
    pub async fn avatar_eligibility(&self) -> Result<Value> {
        self.rpc("GET", "/api/avatar/asset-eligibility", None).await
    }

    pub async fn sessions(&self) -> Result<Value> {
        self.rpc("GET", "/api/session/list", None).await
    }

    /// Archived conversations. They are omitted from the default listing, so
    /// resolving an archived thread needs this separate view.
    pub async fn archived_sessions(&self) -> Result<Value> {
        self.rpc("GET", "/api/session/list?view=archived", None)
            .await
    }

    pub async fn history(&self, session_id: Option<&str>, limit: u32) -> Result<Value> {
        let mut params = json!({ "limit": limit, "transcript_mode": "messages" });
        if let Some(session_id) = session_id {
            params["session_id"] = json!(session_id);
        }
        self.rpc("GET", "/chat/history", Some(params)).await
    }

    /// Subscribe to the live events of one conversation.
    ///
    /// Measured on 2026-12-31 with these two capabilities: `/chat/subscribe`
    /// sends a `res` record and then newline-delimited events as they happen. It
    /// sends no heartbeat, so silence does not tell an idle conversation from a
    /// dead socket. The `seq` of a live event counts something other than the
    /// `seq` in `/chat/history`, so the two must not be compared.
    pub async fn subscribe_chat(&self, session_id: Option<&str>) -> Result<Subscription> {
        let mut params = json!({ "capabilities": ["chat_cancel", "delta_stream"] });
        if let Some(session_id) = session_id {
            params["session_id"] = json!(session_id);
        }
        let connection = self.connect().await?;
        tokio::time::timeout(SUBSCRIBE_TIMEOUT, async {
            let mut subscription = connection.subscribe("/chat/subscribe", params).await?;
            // The `res` record announces nothing, so callers never see it.
            check_subscribed(&subscription.next().await?)?;
            Ok(subscription)
        })
        .await
        .map_err(|_| {
            exit::network(format!(
                "/chat/subscribe did not answer within {}s",
                SUBSCRIBE_TIMEOUT.as_secs()
            ))
        })?
    }

    /// Escape hatch for Hatch routes that do not yet have a dedicated tool.
    /// Any verb and path reaches the gateway's daemon service unchanged, so new
    /// server routes can be exercised without rebuilding the client.
    pub async fn raw_rpc(&self, method: &str, path: &str, params: Option<Value>) -> Result<Value> {
        self.raw_rpc_on(method, path, params, crate::wire::SERVICE_DAEMON)
            .await
    }

    /// Same as [`Self::raw_rpc`] but addressed to a named gateway service.
    ///
    /// The daemon (0) carries /api routes. Other ids exist in the wire
    /// protocol and answer different route sets, so probing for a route that
    /// 404s on the daemon needs this.
    pub async fn raw_rpc_on(
        &self,
        method: &str,
        path: &str,
        params: Option<Value>,
        service: u64,
    ) -> Result<Value> {
        if !path.starts_with('/') {
            bail!("Hatch path must start with '/'; got {path}");
        }
        match method.to_ascii_uppercase().as_str() {
            "GET" | "POST" | "PUT" | "PATCH" | "DELETE" => {}
            other => bail!("unsupported method {other}"),
        }
        self.rpc_on(&method.to_ascii_uppercase(), path, params, service)
            .await
    }

    /// Route one RPC to a specific gateway service.
    async fn rpc_on(
        &self,
        method: &str,
        path: &str,
        params: Option<Value>,
        service: u64,
    ) -> Result<Value> {
        let connection = self.connect().await?;
        let response = connection
            .request(method, path, params, service, RPC_TIMEOUT)
            .await?;
        let response = response.ensure_ok()?;
        if !response.is_json() {
            return Err(exit::api(format!(
                "{path} returned {} bytes of binary data",
                response.body.len()
            )));
        }
        Ok(unwrap_envelope(response.json()?)?)
    }

    /// Send a prompt and collect the streamed events.
    pub async fn ask(
        &self,
        prompt: &str,
        session_id: Option<&str>,
        attachments: &[PathBuf],
        kind: AttachmentKind,
        idle_timeout: std::time::Duration,
    ) -> Result<Vec<Value>> {
        self.ask_with_headers(prompt, session_id, attachments, kind, idle_timeout, &[])
            .await
    }

    /// Same as [`Self::ask`] with caller-supplied headers on the wire. Used for
    /// relay turns, where the correlation ids must reach the gateway.
    pub async fn ask_with_headers(
        &self,
        prompt: &str,
        session_id: Option<&str>,
        attachments: &[PathBuf],
        kind: AttachmentKind,
        idle_timeout: std::time::Duration,
        extra: &[Header],
    ) -> Result<Vec<Value>> {
        if prompt.trim().is_empty() {
            bail!("prompt must not be empty");
        }
        let connection = self.connect().await?;
        let mut items: Vec<Value> = Vec::new();
        for path in attachments {
            items.push(attachment_item(path, kind)?);
        }
        items.push(json!({ "type": "text", "text": prompt }));

        let mut payload = json!({
            "items": items,
            "node_id": self.device_id,
            "capabilities": CHAT_CAPABILITIES,
        });
        if let Some(session_id) = session_id {
            payload["session_id"] = json!(session_id);
        }
        connection
            .stream_events("/chat/stream", payload, idle_timeout, 4000, extra)
            .await
    }

    /// Send a prompt, then poll history until the assistant reply for that turn
    /// appears. `/chat/stream` only acknowledges the submission (one event with
    /// the message and session ids), so the reply has to come from history.
    pub async fn ask_and_wait(
        &self,
        prompt: &str,
        session_id: Option<&str>,
        attachments: &[PathBuf],
        kind: AttachmentKind,
        reply_timeout: std::time::Duration,
        poll_interval: std::time::Duration,
    ) -> Result<AskOutcome> {
        self.ask_and_wait_with_headers(
            prompt,
            session_id,
            attachments,
            kind,
            reply_timeout,
            poll_interval,
            &[],
        )
        .await
    }

    /// Same as [`Self::ask_and_wait`] with caller-supplied headers on the wire.
    pub async fn ask_and_wait_with_headers(
        &self,
        prompt: &str,
        session_id: Option<&str>,
        attachments: &[PathBuf],
        kind: AttachmentKind,
        reply_timeout: std::time::Duration,
        poll_interval: std::time::Duration,
        extra: &[Header],
    ) -> Result<AskOutcome> {
        let events = self
            .ask_with_headers(prompt, session_id, attachments, kind, reply_timeout, extra)
            .await?;
        // A submission that produced no acknowledgement never reached the
        // gateway. Reporting "no reply" for it would read as "the agent stayed
        // silent", which is a different fact and the wrong one to hand back.
        if events.is_empty() {
            return Err(exit::api(format!(
                "the gateway returned no acknowledgement for the submission; the prompt was \
                 not confirmed as delivered"
            )));
        }
        let ack = events.first().cloned().unwrap_or(Value::Null);
        let session_id = ack
            .get("session_id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| session_id.map(str::to_string));
        let sent_message_id = ack
            .get("message_id")
            .and_then(Value::as_str)
            .map(str::to_string);

        let Some(session) = session_id.clone() else {
            return Err(exit::api(format!(
                "the gateway acknowledged the prompt but returned no session id; \
                 poll muse_history manually. ack={ack}"
            )));
        };

        let deadline = std::time::Instant::now() + reply_timeout;
        let mut last_seen: Option<Value> = None;
        // A reply is accepted when its status is terminal. Some routes omit the
        // field entirely, so a second signal is also honoured: the same text
        // seen twice in a row after it has stopped growing.
        let mut previous_text: Option<String> = None;
        let mut stable_polls = 0usize;

        while std::time::Instant::now() < deadline {
            tokio::time::sleep(poll_interval).await;
            let history = match self.history(Some(&session), 40).await {
                Ok(history) => history,
                Err(err) => {
                    last_seen = Some(json!({ "history_error": err.to_string() }));
                    continue;
                }
            };

            if let Some((reply, input)) = find_turn_reply(&history, sent_message_id.as_deref()) {
                return Ok(AskOutcome {
                    session_id: session,
                    sent_message_id,
                    reply,
                    echoed_input: input,
                    events,
                    history: Some(history),
                });
            }

            // Fallback for replies without an explicit terminal status: accept
            // once the text of THIS turn's reply repeats unchanged. The
            // candidate has to be anchored after the submitted message and not
            // streaming, so a quiet moment mid-generation cannot be mistaken
            // for a finished short answer, and the previous turn's reply can
            // never be returned.
            let current = fallback_candidate(&history, sent_message_id.as_deref());
            match (&previous_text, current.as_ref().map(|(_, text)| text)) {
                (Some(before), Some(now)) if before == now && !now.trim().is_empty() => {
                    stable_polls += 1;
                    if stable_polls >= 2 {
                        if let Some((reply, _)) = current {
                            return Ok(AskOutcome {
                                session_id: session,
                                sent_message_id,
                                reply,
                                echoed_input: Value::Null,
                                events,
                                history: Some(history),
                            });
                        }
                    }
                }
                _ => stable_polls = 0,
            }
            previous_text = current.map(|(_, text)| text);
            last_seen = Some(history);
        }
        Ok(AskOutcome {
            session_id: session,
            sent_message_id,
            reply: Value::Null,
            echoed_input: Value::Null,
            events,
            history: last_seen,
        })
    }

    pub async fn cancel_stream(&self, session_id: &str) -> Result<Value> {
        self.rpc(
            "POST",
            "/chat/cancel",
            Some(json!({ "session_id": session_id })),
        )
        .await
    }

    pub async fn fs_list(&self, path: &str) -> Result<Value> {
        self.rpc(
            "POST",
            "/fs/list",
            Some(json!({ "path": normalize_gateway_path(path) })),
        )
        .await
    }

    pub async fn fs_stat(&self, path: &str) -> Result<Value> {
        self.rpc(
            "POST",
            "/fs/stat",
            Some(json!({ "path": normalize_gateway_path(path) })),
        )
        .await
    }

    /// Windowed read. `/fs/reads` takes `{path, len, offset}` and returns the
    /// slice as both base64 and (for UTF-8 content) `text`; the offset was
    /// verified to address mid-file positions.
    pub async fn fs_read_window(
        &self,
        path: &str,
        offset: u64,
        len: usize,
    ) -> Result<(Vec<u8>, Option<String>)> {
        if len == 0 {
            bail!("len must be positive");
        }
        let payload = json!({
            "entries": [{
                "path": normalize_gateway_path(path),
                "len": len,
                "offset": offset,
            }]
        });
        let response = self.rpc("POST", "/fs/reads", Some(payload)).await?;
        let entry = response
            .get("entries")
            .and_then(Value::as_array)
            .and_then(|entries| entries.first())
            .cloned()
            .ok_or_else(|| exit::api(format!("fs/reads returned no entries for {path}")))?;
        if let Some(error) = entry.get("error").and_then(Value::as_str) {
            return Err(exit::api(format!("fs/reads failed for {path}: {error}")));
        }
        let encoded = entry
            .get("data_base64")
            .and_then(Value::as_str)
            .ok_or_else(|| exit::api(format!("fs/reads returned no data for {path}")))?;
        let bytes = base64_decode(encoded)?;
        let text = entry
            .get("text")
            .and_then(Value::as_str)
            .map(str::to_string);
        Ok((bytes, text))
    }

    /// Content search. `/fs/search` accepts `name.contains` and/or `extensions`
    /// and answers with `entries`.
    pub async fn fs_search(&self, query: &str, extensions: &[String]) -> Result<Value> {
        let mut payload = serde_json::Map::new();
        if !query.trim().is_empty() {
            payload.insert("name".to_string(), json!({ "contains": query.trim() }));
        }
        if !extensions.is_empty() {
            payload.insert("extensions".to_string(), json!(extensions));
        }
        if payload.is_empty() {
            bail!("search needs a query or at least one extension");
        }
        self.rpc("POST", "/fs/search", Some(Value::Object(payload)))
            .await
    }

    /// `/fs/library` with `preset` in {media, artifacts, recents}.
    pub async fn fs_library(&self, preset: &str) -> Result<Value> {
        match preset {
            "media" | "artifacts" | "recents" => {}
            other => bail!("unknown library preset `{other}` (media, artifacts, recents)"),
        }
        self.rpc("POST", "/fs/library", Some(json!({ "preset": preset })))
            .await
    }

    /// Create a directory. `/fs/mkdir` requires `recursive`.
    pub async fn fs_mkdir(&self, path: &str, recursive: bool) -> Result<Value> {
        self.rpc(
            "POST",
            "/fs/mkdir",
            Some(json!({
                "path": normalize_gateway_path(path),
                "recursive": recursive,
            })),
        )
        .await
    }

    /// Raw bytes for a path through `/fs/raw` (binary-safe).
    pub async fn fs_download(&self, path: &str) -> Result<Vec<u8>> {
        let normalized = normalize_gateway_path(path);
        let route = format!("/fs/raw/{}", urlencode_path(&normalized));
        self.raw_bytes("GET", &route, None, std::time::Duration::from_secs(600))
            .await
    }

    pub async fn fs_read(&self, path: &str, max_bytes: usize) -> Result<(Vec<u8>, bool)> {
        let normalized = normalize_gateway_path(path);
        if max_bytes == 0 {
            bail!("max_bytes must be positive");
        }
        let route = format!("/fs/raw/{}", urlencode_path(&normalized));
        let connection = self.connect().await?;
        let response = connection
            .request("GET", &route, None, 0, std::time::Duration::from_secs(300))
            .await?
            .ensure_ok()?;
        let truncated = response.body.len() > max_bytes;
        let body = if truncated {
            response.body[..max_bytes].to_vec()
        } else {
            response.body
        };
        Ok((body, truncated))
    }

    pub async fn fs_write(&self, path: &str, data: &[u8], append: bool) -> Result<Value> {
        let normalized = normalize_gateway_path(path);
        let encoded = base64_encode(data);
        // Same ceiling as the chunked upload: this route carries the whole file
        // in one frame, so it is not a "fast route" and must not be judged by
        // the 45 s unary ceiling.
        let connection = self.connect().await?;
        let response = connection
            .request(
                "POST",
                "/fs/write",
                Some(json!({
                    "path": normalized,
                    "data_base64": encoded,
                    "overwrite": !append,
                    "append": append,
                    "create_parent": true,
                })),
                0,
                UPLOAD_TIMEOUT,
            )
            .await?;
        let response = response.ensure_ok()?;
        if !response.is_json() {
            return Err(exit::api(format!(
                "/fs/write returned {} bytes of binary data",
                response.body.len()
            )));
        }
        Ok(unwrap_envelope(response.json()?)?)
    }

    pub async fn fs_delete(&self, path: &str, recursive: bool) -> Result<Value> {
        self.rpc(
            "POST",
            "/fs/delete",
            Some(json!({
                "path": normalize_gateway_path(path),
                "recursive": recursive,
            })),
        )
        .await
    }

    pub async fn fs_rename(&self, from: &str, to: &str) -> Result<Value> {
        self.rpc(
            "POST",
            "/fs/rename",
            Some(json!({
                "source": normalize_gateway_path(from),
                "destination": normalize_gateway_path(to),
                "create_parent": true,
                "overwrite": true,
            })),
        )
        .await
    }

    /// Upload a local file in 512 KiB chunks, staging multi-chunk writes so a
    /// partial transfer never replaces the destination.
    pub async fn fs_upload(&self, local: &Path, remote: &str) -> Result<Value> {
        let metadata = std::fs::metadata(local)
            .map_err(|err| exit::local(format!("cannot read {}: {err}", local.display())))?;
        if !metadata.is_file() {
            return Err(exit::local(format!(
                "{} is not a regular file",
                local.display()
            )));
        }
        let size = metadata.len() as usize;
        let destination = normalize_gateway_path(remote);
        let total_chunks = if size == 0 {
            0
        } else {
            (size + UPLOAD_CHUNK_SIZE - 1) / UPLOAD_CHUNK_SIZE
        };
        let staged = total_chunks > 1;
        let temp = if staged {
            let parent = destination
                .rsplit_once('/')
                .map(|(parent, _)| parent.to_string())
                .unwrap_or_default();
            let name = format!(".upload-{}.part", uuid::Uuid::new_v4());
            if parent.is_empty() {
                name
            } else {
                format!("{parent}/{name}")
            }
        } else {
            destination.clone()
        };

        let result = self.upload_chunks(local, &temp, size, total_chunks).await;
        match result {
            Ok(()) => {
                if staged {
                    let info = self.fs_stat(&temp).await?;
                    let uploaded = info.get("size").and_then(Value::as_u64).unwrap_or_default();
                    if uploaded != size as u64 {
                        let _ = self.fs_delete(&temp, false).await;
                        return Err(exit::api(format!(
                            "upload size mismatch: server reports {uploaded} bytes, local file is {size}"
                        )));
                    }
                    self.fs_rename(&temp, &destination).await?;
                }
                Ok(json!({
                    "path": destination,
                    "size": size,
                    "chunks": total_chunks,
                    "staged": staged,
                }))
            }
            Err(err) => {
                if staged {
                    let _ = self.fs_delete(&temp, false).await;
                }
                Err(err)
            }
        }
    }

    async fn upload_chunks(
        &self,
        local: &Path,
        target: &str,
        size: usize,
        total_chunks: usize,
    ) -> Result<()> {
        use std::io::Read;
        let mut handle = std::fs::File::open(local)?;
        if size == 0 {
            self.write_chunk(target, b"", false).await?;
            return Ok(());
        }
        let mut buffer = vec![0u8; UPLOAD_CHUNK_SIZE];
        for index in 0..total_chunks {
            let read = handle.read(&mut buffer)?;
            if read == 0 {
                return Err(exit::local(format!(
                    "local file ended after {} of {total_chunks} chunks",
                    index
                )));
            }
            self.write_chunk(target, &buffer[..read], index != 0)
                .await?;
        }
        Ok(())
    }

    async fn write_chunk(&self, path: &str, data: &[u8], append: bool) -> Result<()> {
        let connection = self.connect().await?;
        let payload = json!({
            "path": normalize_gateway_path(path),
            "data_base64": base64_encode(data),
            "overwrite": !append,
            "append": append,
            "create_parent": true,
        });
        connection
            .request("POST", "/fs/write", Some(payload), 0, UPLOAD_TIMEOUT)
            .await?
            .ensure_ok()?;
        Ok(())
    }
}

fn load_or_create_device_id(state_path: &Path) -> String {
    let marker = state_path.with_file_name("device.json");
    if let Ok(raw) = std::fs::read_to_string(&marker) {
        if let Ok(value) = serde_json::from_str::<Value>(&raw) {
            if let Some(id) = value.get("device_id").and_then(Value::as_str) {
                return id.to_string();
            }
        }
    }
    let id = uuid::Uuid::new_v4().to_string();
    if let Some(parent) = marker.parent() {
        // The state file itself is 0600; the directory that holds it must not be
        // world-traversable either, or the file mode is the only remaining
        // barrier. 0700 is also what `$XDG_CONFIG_HOME` users expect.
        let _ = std::fs::create_dir_all(parent);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(meta) = std::fs::metadata(parent) {
                let mut perms = meta.permissions();
                perms.set_mode(0o700);
                let _ = std::fs::set_permissions(parent, perms);
            }
        }
    }
    let _ = std::fs::write(
        &marker,
        serde_json::to_string_pretty(&json!({ "device_id": id })).unwrap_or_default(),
    );
    id
}

/// Gateway paths are workspace-relative: strip query/fragment, unify
/// separators, and rebase anything that points outside `workspace/`.
pub fn normalize_gateway_path(value: &str) -> String {
    let mut text = value.trim().to_string();
    if let Some((head, _)) = text.split_once('?') {
        text = head.to_string();
    }
    if let Some((head, _)) = text.split_once('#') {
        text = head.to_string();
    }
    if let Some(stripped) = text.strip_prefix("file://") {
        text = stripped.to_string();
    }
    text = text.replace('\\', "/");
    while text.contains("//") {
        text = text.replace("//", "/");
    }
    text = text.trim_start_matches('/').to_string();
    let parts: Vec<&str> = text.split('/').filter(|part| !part.is_empty()).collect();
    if parts.is_empty() {
        return String::new();
    }
    let rebased: Vec<&str> = if let Some(index) = parts.iter().position(|part| *part == "workspace")
    {
        parts[index..].to_vec()
    } else if parts.len() >= 3 && (parts[0] == "home" || parts[0] == "Users") {
        parts[2..].to_vec()
    } else {
        parts
    };
    rebased.join("/")
}

fn urlencode_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for byte in path.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(*byte as char)
            }
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

/// Query-string encoding. `urlencode_path` deliberately keeps `/` for path
/// segments; a query value must not, so this one encodes it.
fn urlencode_query(value: &str) -> String {
    urlencode_path(value).replace('/', "%2F")
}

pub fn base64_encode(data: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(data)
}

/// How an attachment should be delivered.
///
/// The gateway treats these differently: `image` items are decoded so the agent
/// can see them (a malformed file fails the whole turn), while `file` items are
/// stored at `workspace/user/files/<name>` and referenced as text. Picking one
/// is the caller's decision, so the two flags stay separate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachmentKind {
    Image,
    File,
}

/// Images are inlined into a request the model reads; the gateway's practical
/// budget is a few megabytes.
const IMAGE_LIMIT: usize = 3_500_000;

/// Files are stored, not decoded. 10 MiB transferred intact in testing; past
/// that the single JSON request gets large enough to be worth avoiding.
const FILE_LIMIT: usize = 10_000_000;

/// Map an extension to a MIME type. The gateway accepts any value (probed with
/// pdf, zip, mp4, and json), so an unknown extension reports what it is rather
/// than guessing something the receiver would trust.
pub fn mime_for(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "avif" => "image/avif",
        "heic" => "image/heic",
        "pdf" => "application/pdf",
        "json" => "application/json",
        "txt" | "md" | "log" => "text/plain",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        "xml" => "application/xml",
        "yaml" | "yml" => "application/yaml",
        "zip" => "application/zip",
        "gz" => "application/gzip",
        "tar" => "application/x-tar",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "rs" | "py" | "js" | "ts" | "go" | "c" | "h" | "sh" => "text/plain",
        _ => "application/octet-stream",
    }
}

/// Build one attachment item for `/chat/stream`.
fn attachment_item(path: &Path, kind: AttachmentKind) -> Result<Value> {
    let mime = mime_for(path);
    if kind == AttachmentKind::Image && !mime.starts_with("image/") {
        bail!(
            "{} is not an image ({mime}); pass it with --file instead of --image",
            path.display()
        );
    }
    let raw = std::fs::read(path)
        .map_err(|err| exit::local(format!("cannot read attachment {}: {err}", path.display())))?;
    let limit = match kind {
        AttachmentKind::Image => IMAGE_LIMIT,
        AttachmentKind::File => FILE_LIMIT,
    };
    if raw.len() > limit {
        bail!(
            "attachment {} is {} bytes, over the {limit}-byte limit for {} attachments",
            path.display(),
            raw.len(),
            match kind {
                AttachmentKind::Image => "image",
                AttachmentKind::File => "file",
            }
        );
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("attachment");
    Ok(json!({
        "type": match kind {
            AttachmentKind::Image => "image",
            AttachmentKind::File => "file",
        },
        "mime_type": mime,
        "data_base64": base64_encode(&raw),
        "filename": name,
    }))
}

pub fn base64_decode(text: &str) -> Result<Vec<u8>> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD
        .decode(text)
        .map_err(|err| exit::api(format!("invalid base64 payload: {err}")))
}
