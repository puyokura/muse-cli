use crate::exit;
use crate::noise::CipherState;
use crate::wire::{
    decode_service_frame, decode_service_response, encode_service_frame_request,
    encode_service_request, split_noise_payload, ApplicationRequest, FramePayload, Header,
    Reassembler, SERVICE_DAEMON,
};
use anyhow::{anyhow, bail, Context, Result};
use futures_util::{SinkExt, StreamExt};
use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use tokio::sync::{mpsc, Mutex};
use tokio_tungstenite::tungstenite::Message;

#[derive(Debug)]
pub struct RpcResponse {
    pub status: u32,
    pub body: Vec<u8>,
}

impl RpcResponse {
    pub fn json(&self) -> Result<serde_json::Value> {
        if self.body.is_empty() {
            return Ok(serde_json::Value::Null);
        }
        serde_json::from_slice(&self.body).map_err(|err| {
            exit::api(format!(
                "Hatch RPC returned a non-JSON body ({} bytes): {err}",
                self.body.len()
            ))
        })
    }

    pub fn is_json(&self) -> bool {
        let head = self
            .body
            .iter()
            .find(|byte| !byte.is_ascii_whitespace())
            .copied();
        matches!(
            head,
            Some(b'{') | Some(b'[') | Some(b'"') | Some(b't') | Some(b'f')
        ) || self.body.is_empty()
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn ensure_ok(self) -> Result<Self> {
        if self.status >= 400 {
            let message = format!(
                "Hatch RPC returned HTTP {}: {}",
                self.status,
                truncate(&self.text(), 600)
            );
            if self.status == 401 || auth_error_code(&self.body) {
                return Err(exit::auth(message));
            }
            return Err(exit::http_status(self.status, message));
        }
        Ok(self)
    }
}

fn auth_error_code(body: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) else {
        return false;
    };
    let code = value
        .pointer("/error/code")
        .and_then(serde_json::Value::as_str)
        .or_else(|| value.get("code").and_then(serde_json::Value::as_str));
    matches!(
        code,
        Some("hatchAdmissionInvalidated" | "session_invalid" | "Authentication Error")
    )
}

fn describe_timeout(timeout: std::time::Duration) -> String {
    if timeout.as_secs() >= 1 {
        format!("{:.0}s", timeout.as_secs_f64())
    } else {
        format!("{}ms", timeout.as_millis())
    }
}

fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut out: String = text.chars().take(limit).collect();
    out.push_str("…(truncated)");
    out
}

enum Incoming {
    Frame(crate::wire::ServiceFrame),
    Closed(Option<String>),
}

struct Transport {
    tx: CipherState,
    rx: CipherState,
    reassembler: Reassembler,
}

impl Transport {
    fn seal(&mut self, data: &[u8]) -> Result<Vec<Vec<u8>>> {
        let chunks = split_noise_payload(data).map_err(anyhow::Error::msg)?;
        chunks
            .into_iter()
            .map(|chunk| self.tx.seal(b"", &chunk).map_err(anyhow::Error::msg))
            .collect()
    }

    fn open(&mut self, data: &[u8]) -> Result<Option<crate::wire::ServiceFrame>> {
        let plain = self.rx.open(b"", data).map_err(anyhow::Error::msg)?;
        let Some(assembled) = self.reassembler.feed(&plain).map_err(anyhow::Error::msg)? else {
            return Ok(None);
        };
        let service_payload = decode_service_response(&assembled).map_err(anyhow::Error::msg)?;
        let frame = decode_service_frame(&service_payload).map_err(anyhow::Error::msg)?;
        Ok(Some(frame))
    }
}

pub struct HatchConnection {
    locator: String,
    tx_frames: mpsc::Sender<Vec<u8>>,
    streams: Arc<Mutex<HashMap<i64, mpsc::Sender<Incoming>>>>,
    next_stream_id: AtomicI64,
    locale: String,
    closed: Arc<Mutex<Option<String>>>,

    last_frame_at: Arc<Mutex<Option<std::time::Instant>>>,
}

const STREAM_QUEUE_CAPACITY: usize = 64;

pub fn proxy_url_for_host(
    host: &str,
    secure: bool,
    lookup: impl Fn(&str) -> Option<String>,
) -> Option<url::Url> {
    let names: [&str; 4] = if secure {
        ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"]
    } else {
        ["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"]
    };
    let raw = names.iter().find_map(|name| {
        lookup(name)
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    })?;

    if let Some(no_proxy) = lookup("NO_PROXY").or_else(|| lookup("no_proxy")) {
        if bypasses_proxy(host, &no_proxy) {
            return None;
        }
    }

    let candidate = if raw.contains("://") {
        raw
    } else {
        format!("http://{raw}")
    };
    url::Url::parse(&candidate).ok()
}

fn bypasses_proxy(host: &str, no_proxy: &str) -> bool {
    no_proxy
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|entry| !entry.is_empty())
        .any(|entry| {
            if entry == "*" {
                return true;
            }
            let entry = entry.split('/').next().unwrap_or(entry);

            let entry = match entry.rsplit_once(':') {
                Some((head, port)) if port.chars().all(|c| c.is_ascii_digit()) => head,
                _ => entry,
            };
            let entry = entry.trim_start_matches('.');
            let host = host.trim_start_matches('.');
            host.eq_ignore_ascii_case(entry)
                || host
                    .to_ascii_lowercase()
                    .ends_with(&format!(".{}", entry.to_ascii_lowercase()))
        })
}

async fn open_tunnel(proxy: &url::Url, authority: &str) -> Result<tokio::net::TcpStream> {
    let host = proxy
        .host_str()
        .ok_or_else(|| anyhow!("the proxy URL has no host"))?;
    let port = proxy.port_or_known_default().unwrap_or(8080);
    let mut stream = tokio::net::TcpStream::connect((host, port))
        .await
        .with_context(|| format!("could not reach the proxy at {host}:{port}"))?;
    let _ = stream.set_nodelay(true);

    let mut request = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if !proxy.username().is_empty() {
        use base64::Engine as _;
        let password = proxy.password().unwrap_or("");
        let pair = format!("{}:{password}", proxy.username());
        let encoded = base64::engine::general_purpose::STANDARD.encode(pair);
        request.push_str(&format!("Proxy-Authorization: Basic {encoded}\r\n"));
    }
    request.push_str("Proxy-Connection: keep-alive\r\n\r\n");

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    stream
        .write_all(request.as_bytes())
        .await
        .with_context(|| format!("could not send CONNECT to the proxy at {host}:{port}"))?;

    let mut head = Vec::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if head.len() > 16 * 1024 {
            bail!("the proxy answered the CONNECT with an oversized response");
        }
        if std::time::Instant::now() > deadline {
            bail!("the proxy did not answer the CONNECT within 10s");
        }
        let mut byte = [0u8; 1];
        match stream.read_exact(&mut byte).await {
            Ok(_) => head.push(byte[0]),
            Err(err) => {
                return Err(anyhow!("the proxy closed during the CONNECT: {err}"));
            }
        }
        if head.ends_with(b"\r\n\r\n") {
            break;
        }
    }

    let head = String::from_utf8_lossy(&head);
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("?");
    let ok = status
        .parse::<u16>()
        .map(|code| (200..300).contains(&code))
        .unwrap_or(false);
    if !ok {
        bail!("the proxy refused CONNECT {authority}: HTTP {status}");
    }
    Ok(stream)
}

async fn dial_websocket(
    ws_url: &str,
) -> Result<(
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    tokio_tungstenite::tungstenite::handshake::client::Response,
)> {
    let parsed = url::Url::parse(ws_url).with_context(|| "the websocket URL did not parse")?;
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow!("the websocket URL has no host"))?
        .to_string();
    let secure = parsed.scheme() == "wss";
    let port = parsed
        .port_or_known_default()
        .unwrap_or(if secure { 443 } else { 80 });

    let Some(proxy) = proxy_url_for_host(&host, secure, |name| std::env::var(name).ok()) else {
        return tokio_tungstenite::connect_async(ws_url)
            .await
            .map_err(|err| anyhow!("{err}"));
    };

    let authority = format!("{host}:{port}");
    let tunnel = open_tunnel(&proxy, &authority).await?;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
    let request = ws_url
        .into_client_request()
        .map_err(|err| anyhow!("could not build the websocket request: {err}"))?;

    tokio_tungstenite::client_async_tls_with_config(request, tunnel, None, None)
        .await
        .map_err(|err| anyhow!("{err}"))
}

impl HatchConnection {
    pub async fn connect(ws_url: &str, locale: &str) -> Result<Self> {
        Self::connect_inner(ws_url, locale)
            .await
            .map_err(|err| exit::network(format!("{err:#}")))
    }

    async fn connect_inner(ws_url: &str, locale: &str) -> Result<Self> {
        let locator = redact_url(ws_url);
        let (stream, _) = dial_websocket(ws_url)
            .await
            .with_context(|| format!("Hatch WebSocket connect failed for {locator}"))?;
        let (mut sink, mut source) = stream.split();

        let mut initiator = crate::noise::Initiator::new();
        let message1 = initiator.write_message1().map_err(anyhow::Error::msg)?;
        sink.send(Message::Binary(message1)).await?;

        let message2 = tokio::time::timeout(std::time::Duration::from_secs(20), source.next())
            .await
            .map_err(|_| anyhow!("Noise handshake timed out waiting for the responder message"))?
            .ok_or_else(|| anyhow!("Hatch closed the socket during the Noise handshake"))??;
        let bytes = match message2 {
            Message::Binary(data) => data,
            Message::Close(frame) => bail!(
                "Hatch closed the socket during the Noise handshake: {}",
                frame
                    .map(|f| format!("{} {}", f.code, f.reason))
                    .unwrap_or_default()
            ),
            other => bail!("expected a binary Noise handshake message, got {other:?}"),
        };
        let attestation = initiator
            .read_message2(&bytes)
            .map_err(|err| anyhow!(err))
            .context("Noise message2 decryption failed")?;
        let message3 = initiator.write_message3().map_err(|err| anyhow!(err))?;
        sink.send(Message::Binary(message3)).await?;
        let remote_static_present = initiator.remote_static().is_some();
        let (tx, rx) = initiator.split().map_err(anyhow::Error::msg)?;

        let transport = Arc::new(Mutex::new(Transport {
            tx,
            rx,
            reassembler: Reassembler::new(),
        }));
        let streams: Arc<Mutex<HashMap<i64, mpsc::Sender<Incoming>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let closed = Arc::new(Mutex::new(None::<String>));
        let last_frame_at = Arc::new(Mutex::new(None::<std::time::Instant>));
        let (frame_tx, mut frame_rx) = mpsc::channel::<Vec<u8>>(STREAM_QUEUE_CAPACITY);

        {
            let transport = transport.clone();
            let streams = streams.clone();
            let closed = closed.clone();
            let last_frame_at = last_frame_at.clone();
            tokio::spawn(async move {
                loop {
                    let message = match source.next().await {
                        Some(Ok(message)) => message,
                        Some(Err(err)) => {
                            *closed.lock().await = Some(err.to_string());
                            break;
                        }
                        None => {
                            *closed.lock().await = Some("gateway ended the stream".to_string());
                            break;
                        }
                    };
                    let data = match message {
                        Message::Binary(data) => data,
                        Message::Close(frame) => {
                            let text = frame
                                .map(|f| format!("gateway closed: {} {}", f.code, f.reason))
                                .unwrap_or_else(|| "gateway closed the socket".to_string());
                            *closed.lock().await = Some(text);
                            break;
                        }
                        _ => continue,
                    };
                    let frame = {
                        let mut transport = transport.lock().await;
                        match transport.open(&data) {
                            Ok(frame) => frame,
                            Err(err) => {
                                *closed.lock().await = Some(err.to_string());
                                break;
                            }
                        }
                    };
                    let Some(frame) = frame else { continue };
                    let stream_id = frame.stream_id;
                    *last_frame_at.lock().await = Some(std::time::Instant::now());
                    let sender = streams.lock().await.get(&stream_id).cloned();
                    if let Some(sender) = sender {
                        if sender.try_send(Incoming::Frame(frame)).is_err() {
                            streams.lock().await.remove(&stream_id);
                        }
                    }
                }
                let reason = closed.lock().await.clone();
                for (_, sender) in streams.lock().await.drain() {
                    let _ = sender.try_send(Incoming::Closed(reason.clone()));
                }
            });
        }

        {
            let transport = transport.clone();
            let closed = closed.clone();
            tokio::spawn(async move {
                while let Some(payload) = frame_rx.recv().await {
                    let sealed = {
                        let mut transport = transport.lock().await;
                        transport.seal(&payload)
                    };
                    match sealed {
                        Ok(frames) => {
                            for frame in frames {
                                if sink.send(Message::Binary(frame)).await.is_err() {
                                    *closed.lock().await =
                                        Some("websocket write failed".to_string());
                                    return;
                                }
                            }
                        }
                        Err(err) => {
                            *closed.lock().await = Some(format!("noise seal failed: {err}"));
                            return;
                        }
                    }
                }
            });
        }

        tracing::debug!(
            target: "muse_mcp::noise",
            attestation_bytes = attestation.len(),
            remote_static_present,
            "Noise XX handshake completed"
        );

        Ok(Self {
            locator,
            tx_frames: frame_tx,
            streams,
            next_stream_id: AtomicI64::new(1),
            locale: locale.to_string(),
            closed,
            last_frame_at,
        })
    }

    fn headers(&self, json_body: bool, extra: &[Header]) -> Vec<Header> {
        merge_headers(json_body, &self.locale, extra)
    }

    async fn open_stream(
        &self,
        method: &str,
        path: &str,
        body: Vec<u8>,
        json_body: bool,
        service: u64,
        extra: &[Header],
    ) -> Result<(i64, mpsc::Receiver<Incoming>)> {
        let closed_reason = { self.closed.lock().await.clone() };
        if let Some(reason) = closed_reason {
            return Err(exit::closed(format!(
                "Hatch connection is closed: {reason}"
            )));
        }
        let stream_id = self.next_stream_id.fetch_add(1, Ordering::SeqCst);
        let request = ApplicationRequest {
            verb: method.to_string(),
            path: path.to_string(),
            headers: self.headers(json_body, extra),
            body,
            end_body: true,
        };
        let service_frame = encode_service_frame_request(stream_id, &request);
        let envelope = encode_service_request(service, &service_frame);

        let (sender, receiver) = mpsc::channel(STREAM_QUEUE_CAPACITY);
        {
            let mut streams = self.streams.lock().await;

            streams.retain(|_, sender| !sender.is_closed());
            streams.insert(stream_id, sender);
        }

        let closed_now = { self.closed.lock().await.clone() };
        if let Some(reason) = closed_now {
            self.streams.lock().await.remove(&stream_id);
            return Err(exit::closed(format!(
                "Hatch connection is closed: {reason}"
            )));
        }
        if self.tx_frames.send(envelope).await.is_err() {
            self.streams.lock().await.remove(&stream_id);
            return Err(exit::closed(format!(
                "Hatch writer task is not running ({})",
                self.locator
            )));
        }
        Ok((stream_id, receiver))
    }

    pub async fn request(
        &self,
        method: &str,
        path: &str,
        params: Option<serde_json::Value>,
        service: u64,
        timeout: std::time::Duration,
    ) -> Result<RpcResponse> {
        self.request_with_headers(method, path, params, service, timeout, &[])
            .await
    }

    pub async fn request_with_headers(
        &self,
        method: &str,
        path: &str,
        params: Option<serde_json::Value>,
        service: u64,
        timeout: std::time::Duration,
        extra: &[Header],
    ) -> Result<RpcResponse> {
        let (path, body, json_body) = encode_request(method, path, params)?;
        let (stream_id, mut receiver) = self
            .open_stream(method, &path, body, json_body, service, extra)
            .await?;

        let started = std::time::Instant::now();
        let result = tokio::time::timeout(timeout, async {
            let mut status = 0u32;
            let mut chunks: Vec<u8> = Vec::new();
            loop {
                let incoming = receiver.recv().await.ok_or_else(|| {
                    exit::closed(format!("Hatch stream {stream_id} ended without a response"))
                })?;
                match incoming {
                    Incoming::Closed(reason) => {
                        return Err(exit::closed(format!(
                            "Hatch connection closed during {method} {path}: {}",
                            reason.unwrap_or_else(|| "unknown".to_string())
                        )));
                    }
                    Incoming::Frame(frame) => match frame.payload {
                        FramePayload::Reset { code, reason } => {
                            return Err(exit::network(format!(
                                "Hatch stream reset (code {code}): {reason}"
                            )));
                        }
                        FramePayload::Response(response) => {
                            status = response.status;
                            chunks.extend_from_slice(&response.body);
                            if response.end_body {
                                break;
                            }
                        }
                        FramePayload::BodyChunk { data, end_body } => {
                            chunks.extend_from_slice(&data);
                            if end_body {
                                break;
                            }
                        }
                    },
                }
            }
            Ok::<RpcResponse, anyhow::Error>(RpcResponse {
                status,
                body: chunks,
            })
        })
        .await;

        self.streams.lock().await.remove(&stream_id);
        match result {
            Ok(inner) => inner,
            Err(_) => {
                let busy = {
                    let last = self.last_frame_at.lock().await;
                    matches!(*last, Some(at) if at >= started)
                };
                if busy {
                    return Err(exit::network(format!(
                        "Hatch RPC {method} {path} timed out after {}; the socket is \
                         still carrying other traffic, so this route is slow rather than dead",
                        describe_timeout(timeout)
                    )));
                }
                self.close().await;
                Err(exit::network(format!(
                    "Hatch RPC {method} {path} timed out after {}; the connection was \
                     discarded so the next call reconnects",
                    describe_timeout(timeout)
                )))
            }
        }
    }

    pub async fn stream_events(
        &self,
        path: &str,
        params: serde_json::Value,
        idle_timeout: std::time::Duration,
        max_events: usize,
        extra: &[Header],
    ) -> Result<Vec<serde_json::Value>> {
        let (path, body, json_body) = encode_request("POST", path, Some(params))?;
        let (stream_id, mut receiver) = self
            .open_stream("POST", &path, body, json_body, SERVICE_DAEMON, extra)
            .await?;
        let mut buffer: Vec<u8> = Vec::new();
        let mut events = Vec::new();

        loop {
            let incoming = match tokio::time::timeout(idle_timeout, receiver.recv()).await {
                Ok(None) => {
                    self.streams.lock().await.remove(&stream_id);
                    self.close().await;
                    return Err(exit::network(format!(
                        "Hatch stream {path} ended without a terminal frame; the connection \
                         was discarded"
                    )));
                }
                Ok(Some(incoming)) => incoming,
                Err(_) => {
                    self.streams.lock().await.remove(&stream_id);
                    self.close().await;
                    return Err(exit::network(format!(
                        "Hatch stream {path} went silent for {:.0}s; the connection was \
                         discarded so the next call reconnects",
                        idle_timeout.as_secs_f64()
                    )));
                }
            };
            match incoming {
                Incoming::Closed(reason) => {
                    if events.is_empty() {
                        self.streams.lock().await.remove(&stream_id);
                        return Err(exit::network(format!(
                            "Hatch stream closed before any event: {}",
                            reason.unwrap_or_else(|| "unknown".to_string())
                        )));
                    }
                    break;
                }
                Incoming::Frame(frame) => {
                    let ended = match append_frame(&mut buffer, frame.payload) {
                        Ok(ended) => ended,
                        Err(err) => {
                            self.streams.lock().await.remove(&stream_id);
                            return Err(err);
                        }
                    };
                    events.extend(std::iter::from_fn(|| take_record(&mut buffer)));
                    if ended || events.len() >= max_events {
                        break;
                    }
                }
            }
        }

        if !buffer.is_empty() {
            let text = String::from_utf8_lossy(&buffer);
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(text.trim()) {
                events.push(value);
            }
        }
        self.streams.lock().await.remove(&stream_id);
        Ok(events)
    }

    pub async fn subscribe(&self, path: &str, params: serde_json::Value) -> Result<Subscription> {
        let (path, body, json_body) = encode_request("POST", path, Some(params))?;
        let (_, receiver) = self
            .open_stream("POST", &path, body, json_body, SERVICE_DAEMON, &[])
            .await?;
        let mut subscription = Subscription {
            receiver,
            buffer: Vec::new(),
        };
        subscription.receive().await?;
        Ok(subscription)
    }

    pub async fn close(&self) {
        let mut slot = self.closed.lock().await;
        if slot.is_none() {
            *slot = Some("closed by client".to_string());
        }
        drop(slot);
        let senders: Vec<_> = self.streams.lock().await.drain().map(|(_, s)| s).collect();
        for sender in senders {
            let _ = sender.try_send(Incoming::Closed(Some("closed by client".to_string())));
        }
    }

    pub async fn closed_reason(&self) -> Option<String> {
        self.closed.lock().await.clone()
    }
}

pub struct Subscription {
    receiver: mpsc::Receiver<Incoming>,

    buffer: Vec<u8>,
}

impl Subscription {
    pub async fn next(&mut self) -> Result<serde_json::Value> {
        loop {
            if let Some(record) = take_record(&mut self.buffer) {
                return Ok(record);
            }
            self.receive().await?;
        }
    }

    async fn receive(&mut self) -> Result<()> {
        let ended = match self.receiver.recv().await {
            Some(Incoming::Frame(frame)) => append_frame(&mut self.buffer, frame.payload),
            Some(Incoming::Closed(reason)) => Err(exit::closed(format!(
                "Hatch connection closed during the subscription: {}",
                reason.unwrap_or_else(|| "unknown".to_string())
            ))),
            None => Err(exit::closed("the gateway ended the subscription")),
        };
        if !matches!(ended, Ok(false)) {
            self.receiver.close();
        }
        ended.map(|_| ())
    }
}

fn append_frame(buffer: &mut Vec<u8>, payload: FramePayload) -> Result<bool> {
    match payload {
        FramePayload::Reset { code, reason } => Err(exit::network(format!(
            "Hatch stream reset (code {code}): {reason}"
        ))),
        FramePayload::Response(response) => {
            if response.status >= 400 {
                return Err(exit::http_status(
                    response.status,
                    format!(
                        "Hatch stream returned HTTP {}: {}",
                        response.status,
                        truncate(&String::from_utf8_lossy(&response.body), 400)
                    ),
                ));
            }
            buffer.extend_from_slice(&response.body);
            Ok(response.end_body)
        }
        FramePayload::BodyChunk { data, end_body } => {
            buffer.extend_from_slice(&data);
            Ok(end_body)
        }
    }
}

fn take_record(buffer: &mut Vec<u8>) -> Option<serde_json::Value> {
    while let Some(index) = buffer.iter().position(|b| *b == b'\n') {
        let line: Vec<u8> = buffer.drain(..=index).collect();
        let text = String::from_utf8_lossy(&line);
        if let Ok(value) = serde_json::from_str(text.trim()) {
            return Some(value);
        }
    }
    None
}

fn encode_request(
    method: &str,
    path: &str,
    params: Option<serde_json::Value>,
) -> Result<(String, Vec<u8>, bool)> {
    match method.to_ascii_uppercase().as_str() {
        "GET" => {
            let Some(serde_json::Value::Object(map)) = params else {
                return Ok((path.to_string(), Vec::new(), false));
            };
            if map.is_empty() {
                return Ok((path.to_string(), Vec::new(), false));
            }
            let pairs: Vec<String> = map
                .iter()
                .map(|(key, value)| {
                    let rendered = match value {
                        serde_json::Value::String(text) => text.clone(),
                        other => other.to_string(),
                    };
                    format!("{}={}", urlencode(key), urlencode(&rendered))
                })
                .collect();
            let separator = if path.contains('?') { '&' } else { '?' };
            Ok((
                format!("{path}{separator}{}", pairs.join("&")),
                Vec::new(),
                false,
            ))
        }
        _ => {
            let value = params.unwrap_or_else(|| serde_json::json!({}));
            Ok((path.to_string(), serde_json::to_vec(&value)?, true))
        }
    }
}

fn urlencode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char)
            }
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

fn redact_url(url: &str) -> String {
    let Ok(mut parsed) = reqwest::Url::parse(url) else {
        return "<unparsable websocket url>".to_string();
    };
    let keys: Vec<String> = parsed.query_pairs().map(|(k, _)| k.to_string()).collect();
    if keys
        .iter()
        .any(|k| k == "auth_token" || k == "notary_token")
    {
        let host = parsed.host_str().unwrap_or("unknown").to_string();
        let vm_id = parsed
            .query_pairs()
            .find(|(k, _)| k == "vm_id")
            .map(|(_, v)| v.to_string())
            .unwrap_or_default();
        return format!("wss://{host}/v1/noise?vm_id={vm_id}&auth_token=REDACTED");
    }
    parsed.set_query(None);
    parsed.to_string()
}

pub(crate) fn merge_headers(json_body: bool, locale: &str, extra: &[Header]) -> Vec<Header> {
    let mut headers = Vec::new();
    if json_body {
        headers.push(Header::new("Content-Type", "application/json"));
    }
    let request_id = extra
        .iter()
        .find(|header| header.key.eq_ignore_ascii_case("x-request-id"))
        .map(|header| header.value.clone())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    headers.push(Header::new("x-request-id", &request_id));
    headers.push(Header::new("x-app-id", "hatch-web"));
    headers.push(Header::new("Accept-Language", locale));
    for header in extra {
        if header.key.eq_ignore_ascii_case("x-request-id") {
            continue;
        }
        headers.push(header.clone());
    }
    headers
}
