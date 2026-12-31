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

const RPC_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(45);

const SUBSCRIBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

const UPLOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);

const BATCH_DECIDE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(55);
pub const UPLOAD_CHUNK_SIZE: usize = 512 * 1024;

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

pub(crate) const RECONNECT_ATTEMPTS: usize = 2;

fn looks_like_a_dead_socket(err: &anyhow::Error) -> bool {
    let text = format!("{err:#}");
    text.contains("Hatch connection is closed")
        || text.contains("Hatch connection closed")
        || text.contains("Connection reset without closing handshake")
        || text.contains("Hatch stream ended without a response")
        || text.contains("Hatch writer task is not running")
}

fn retryable_after_socket_drop(method: &str) -> bool {
    method.eq_ignore_ascii_case("GET")
}

pub(crate) fn is_reusable(closed_reason: Option<&str>) -> bool {
    closed_reason.is_none()
}

fn looks_like_auth_failure(err: &anyhow::Error) -> bool {
    let text = format!("{err:#}");
    text.contains("HTTP 401")
        || text.contains("hatchAdmissionInvalidated")
        || text.contains("session_invalid")
        || text.contains("Authentication Error")
}

fn event_status(event: &Value) -> Option<&str> {
    event.get("status").and_then(Value::as_str).or_else(|| {
        event
            .get("payload")
            .and_then(|payload| payload.get("status"))
            .and_then(Value::as_str)
    })
}

pub(crate) fn is_streaming_event(event: &Value) -> bool {
    if matches!(
        event_status(event),
        Some("streaming") | Some("in_progress") | Some("generating")
    ) {
        return true;
    }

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

fn is_settled(event: &Value) -> bool {
    matches!(
        event_status(event),
        Some("completed") | Some("failed") | Some("error")
    )
}

const SETTLE_TIME: std::time::Duration = std::time::Duration::from_secs(5);

pub(crate) fn is_finished(event: &Value, unchanged_for: std::time::Duration) -> bool {
    if is_streaming_event(event) {
        return false;
    }

    !is_reply(event) || is_settled(event) || unchanged_for >= SETTLE_TIME
}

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

pub(crate) fn may_add_history(record: &Value) -> bool {
    let name = ["event", "event_name", "type"]
        .iter()
        .find_map(|key| record.get(key)?.as_str());
    !matches!(
        name,
        Some("agent.status" | "delta.message_start" | "delta.text_append")
    )
}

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
    connect_lock: Mutex<()>,
    connection: Mutex<Option<Arc<HatchConnection>>>,
    bootstrap: Mutex<Option<Bootstrap>>,
    device_id: String,
    state_path: PathBuf,
}

fn bootstrap_vm_id_from(bootstrap: &Bootstrap) -> Option<String> {
    let id = bootstrap.vm_id();
    if id.trim().is_empty() {
        None
    } else {
        Some(id)
    }
}

fn tail(items: &[String], count: usize) -> Vec<String> {
    let start = items.len().saturating_sub(count);
    items[start..].to_vec()
}

pub struct AskOutcome {
    pub session_id: String,
    pub sent_message_id: Option<String>,
    pub reply: Value,
    pub events: Vec<Value>,
    pub history: Option<Value>,
}

#[derive(Debug, Clone, Copy)]
pub struct WaitLimits {
    pub reply_timeout: std::time::Duration,
    pub poll_interval: std::time::Duration,
}

fn find_turn_reply(history: &Value, sent_message_id: Option<&str>) -> Option<Value> {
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
        let index = anchor?;
        let start = if is_reply(&events[index]) {
            index
        } else {
            index + 1
        };
        for event in events.iter().skip(start) {
            if is_ready(event) {
                return Some(event.clone());
            }
        }
        return None;
    }

    let reply = events.iter().rev().find(|event| is_ready(event))?;
    Some(reply.clone())
}

impl MuseClient {
    pub fn new(state_path: PathBuf) -> Result<Self> {
        let http = MuseHttp::new(state_path.clone())?;
        let device_id = load_or_create_device_id(&state_path);
        Ok(Self {
            http: Mutex::new(http),
            connect_lock: Mutex::new(()),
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

    pub async fn connect(&self) -> Result<Arc<HatchConnection>> {
        if let Some(existing) = self.reusable_cached().await {
            return Ok(existing);
        }
        let _connect_guard = self.connect_lock.lock().await;
        if let Some(existing) = self.reusable_cached().await {
            return Ok(existing);
        }
        let mut http = self.http.lock().await;
        let bootstrap = http.bootstrap().await?;
        let bootstrap = http.hatch_token(&bootstrap).await?;
        let candidates = bootstrap.websocket_candidates();
        drop(http);

        tracing::debug!(
            target: "muse_mcp::noise",
            candidates = candidates.len(),
            "dialling Hatch candidates"
        );
        const ROUNDS: usize = 2;
        let rounds = ROUNDS;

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

                    Err(err) => failures.push(format!("{err:#}")),
                }
            }
        }

        let Some(vm_id) = bootstrap_vm_id_from(&bootstrap) else {
            return Err(exit::network(format!(
                "no Hatch gateway accepted the connection after {rounds} rounds, and the \
                 bootstrap exposed no vm_id to wake: {}",
                failures.join(" | ")
            )));
        };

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

    async fn reusable_cached(&self) -> Option<Arc<HatchConnection>> {
        let cached = { self.connection.lock().await.clone() };
        let existing = cached?;
        if is_reusable(existing.closed_reason().await.as_deref()) {
            return Some(existing);
        }

        let reason = existing.closed_reason().await;
        tracing::info!(
            target: "muse_mcp::noise",
            reason = ?reason,
            "dropping a closed Hatch connection and reconnecting"
        );

        let taken = { self.connection.lock().await.take() };
        match taken {
            Some(taken) if Arc::ptr_eq(&taken, &existing) => taken.close().await,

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

            tracing::info!(
                target: "muse_mcp::noise",
                "closed the Hatch connection"
            );
        }
    }

    pub(crate) async fn disconnect_if_same(&self, failed: &Arc<HatchConnection>) {
        let dropped = {
            let mut slot = self.connection.lock().await;
            if slot
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, failed))
            {
                slot.take()
            } else {
                None
            }
        };
        if let Some(connection) = dropped {
            connection.close().await;
            tracing::info!(
                target: "muse_mcp::noise",
                "closed the failed Hatch connection"
            );
        }
    }

    async fn rpc(&self, method: &str, path: &str, params: Option<Value>) -> Result<Value> {
        let idempotent = retryable_after_socket_drop(method);
        let mut attempt = 0usize;
        loop {
            attempt += 1;
            let connection = self.connect().await?;
            match self
                .rpc_on_connection(&connection, method, path, params.clone())
                .await
            {
                Ok(value) => return Ok(value),
                Err(err) if looks_like_a_dead_socket(&err) => {
                    self.disconnect_if_same(&connection).await;
                    if idempotent && attempt < RECONNECT_ATTEMPTS {
                        tracing::info!(
                            target: "muse_mcp::noise",
                            path,
                            attempt,
                            "socket died mid-request; dialling again"
                        );
                        continue;
                    }
                    return Err(err);
                }
                Err(err) => {
                    return self
                        .recover_and_retry(err, method, path, params, &connection)
                        .await
                }
            }
        }
    }

    async fn recover_and_retry(
        &self,
        err: anyhow::Error,
        method: &str,
        path: &str,
        params: Option<Value>,
        failed: &Arc<HatchConnection>,
    ) -> Result<Value> {
        if !looks_like_auth_failure(&err) {
            return Err(err);
        }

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
                self.disconnect_if_same(failed).await;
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

    async fn rpc_once(&self, method: &str, path: &str, params: Option<Value>) -> Result<Value> {
        let connection = self.connect().await?;
        self.rpc_on_connection(&connection, method, path, params)
            .await
    }

    async fn rpc_on_connection(
        &self,
        connection: &Arc<HatchConnection>,
        method: &str,
        path: &str,
        params: Option<Value>,
    ) -> Result<Value> {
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
        unwrap_envelope(response.json()?)
    }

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

    pub async fn approvals(&self) -> Result<Value> {
        self.raw_rpc_on("GET", "/approvals", None, crate::wire::SERVICE_SENTINEL)
            .await
    }

    pub async fn decide_approvals(&self, decisions: Value) -> Result<Value> {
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

    pub async fn peers(&self) -> Result<Value> {
        self.rpc("GET", "/api/peers", None).await
    }

    pub async fn peers_inbox(&self) -> Result<Value> {
        self.rpc("GET", "/api/peers/inbox", None).await
    }

    pub async fn peers_invites(&self) -> Result<Value> {
        self.rpc("GET", "/api/peers/invites", None).await
    }

    pub async fn peer_pair_clip(&self, muse_id: &str, clip_id: &str) -> Result<Value> {
        let path = format!(
            "/api/peers/{}/pair-clip/{}",
            urlencode_path(muse_id),
            urlencode_path(clip_id)
        );
        self.rpc("POST", &path, Some(json!({}))).await
    }

    pub async fn experiences_search(&self, query: &str) -> Result<Value> {
        let path = format!("/api/search/destinations?query={}", urlencode_query(query));
        self.rpc("GET", &path, None).await
    }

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

    pub async fn avatar_eligibility(&self) -> Result<Value> {
        self.rpc("GET", "/api/avatar/asset-eligibility", None).await
    }

    pub async fn sessions(&self) -> Result<Value> {
        self.rpc("GET", "/api/session/list", None).await
    }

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

    pub async fn subscribe_chat(&self, session_id: Option<&str>) -> Result<Subscription> {
        let mut params = json!({ "capabilities": ["chat_cancel", "delta_stream"] });
        if let Some(session_id) = session_id {
            params["session_id"] = json!(session_id);
        }
        let connection = self.connect().await?;
        tokio::time::timeout(SUBSCRIBE_TIMEOUT, async {
            let mut subscription = connection.subscribe("/chat/subscribe", params).await?;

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

    pub async fn raw_rpc(&self, method: &str, path: &str, params: Option<Value>) -> Result<Value> {
        self.raw_rpc_on(method, path, params, crate::wire::SERVICE_DAEMON)
            .await
    }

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
        unwrap_envelope(response.json()?)
    }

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
            WaitLimits {
                reply_timeout,
                poll_interval,
            },
            &[],
        )
        .await
    }

    pub async fn ask_and_wait_with_headers(
        &self,
        prompt: &str,
        session_id: Option<&str>,
        attachments: &[PathBuf],
        kind: AttachmentKind,
        wait: WaitLimits,
        extra: &[Header],
    ) -> Result<AskOutcome> {
        let events = self
            .ask_with_headers(
                prompt,
                session_id,
                attachments,
                kind,
                wait.reply_timeout,
                extra,
            )
            .await?;

        if events.is_empty() {
            return Err(exit::api(
                "the gateway returned no acknowledgement for the submission; the prompt was \
                 not confirmed as delivered",
            ));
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

        let deadline = std::time::Instant::now() + wait.reply_timeout;
        let mut last_seen: Option<Value> = None;

        let mut previous_text: Option<String> = None;
        let mut stable_polls = 0usize;

        while std::time::Instant::now() < deadline {
            tokio::time::sleep(wait.poll_interval).await;
            let history = match self.history(Some(&session), 40).await {
                Ok(history) => history,
                Err(err) => {
                    last_seen = Some(json!({ "history_error": err.to_string() }));
                    continue;
                }
            };

            if let Some(reply) = find_turn_reply(&history, sent_message_id.as_deref()) {
                return Ok(AskOutcome {
                    session_id: session,
                    sent_message_id,
                    reply,
                    events,
                    history: Some(history),
                });
            }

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

    pub async fn fs_library(&self, preset: &str) -> Result<Value> {
        match preset {
            "media" | "artifacts" | "recents" => {}
            other => bail!("unknown library preset `{other}` (media, artifacts, recents)"),
        }
        self.rpc("POST", "/fs/library", Some(json!({ "preset": preset })))
            .await
    }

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
        unwrap_envelope(response.json()?)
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
        let total_chunks = size.div_ceil(UPLOAD_CHUNK_SIZE);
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

fn urlencode_query(value: &str) -> String {
    urlencode_path(value).replace('/', "%2F")
}

pub fn base64_encode(data: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(data)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachmentKind {
    Image,
    File,
}

const IMAGE_LIMIT: usize = 3_500_000;

const FILE_LIMIT: usize = 10_000_000;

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
