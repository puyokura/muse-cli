//! Noise-over-WebSocket transport with multiplexed request streams.
//!
//! One WebSocket carries every RPC. Each request allocates a `stream_id`; the
//! reader task decrypts frames and routes them to the owning stream's channel.

use crate::exit;
use crate::noise::CipherState;
use crate::wire::{
    decode_service_frame, decode_service_response, encode_service_frame_request,
    encode_service_request, split_noise_payload, ApplicationRequest, ApplicationResponse,
    FramePayload, Header, Reassembler, SERVICE_DAEMON,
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
    #[allow(dead_code)]
    pub headers: Vec<Header>,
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

    /// Binary payloads (`/fs/raw/*`, `/fs/export`, media handles) are not JSON.
    /// Callers that can accept bytes use this instead of `json`.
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
            return Err(exit::http_status(
                self.status,
                format!(
                    "Hatch RPC returned HTTP {}: {}",
                    self.status,
                    truncate(&self.text(), 600)
                ),
            ));
        }
        Ok(self)
    }
}

/// Render a ceiling without rounding it to nothing: a 150 ms test window and a
/// 45 s ceiling must not both print as "0s".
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
        Ok(chunks
            .into_iter()
            .map(|chunk| self.tx.seal(b"", &chunk))
            .collect())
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
    tx_frames: mpsc::UnboundedSender<Vec<u8>>,
    streams: Arc<Mutex<HashMap<i64, mpsc::UnboundedSender<Incoming>>>>,
    next_stream_id: AtomicI64,
    locale: String,
    closed: Arc<Mutex<Option<String>>>,
    /// When the reader last handed a frame to anybody.
    ///
    /// A request that times out may mean "this route is slow" or "the socket is
    /// dead", and those need opposite responses: the first must leave the
    /// shared connection alone, because other callers are mid-flight on it; the
    /// second must discard it. Recent traffic is the discriminator.
    last_frame_at: Arc<Mutex<Option<std::time::Instant>>>,
}

/// The proxy a WebSocket dial should go through, if the environment asks for one.
///
/// reqwest already honours the proxy environment for the HTTP surface, but
/// tungstenite opens its own TCP socket and knows nothing about proxies. On a
/// host where the gateway is only reachable through a CONNECT tunnel, that made
/// REST work while every gateway dial failed — the client looked broken when
/// only the path was different. Reading the same variables here closes that gap.
///
/// `lookup` is injected so the decision can be tested without touching the
/// process environment, which is shared across parallel tests.
pub fn proxy_url_for_host(
    host: &str,
    secure: bool,
    lookup: impl Fn(&str) -> Option<String>,
) -> Option<url::Url> {
    // curl's precedence: the scheme's own variable, then ALL_PROXY. A plain
    // HTTP_PROXY must not silently capture a wss:// dial.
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

    // `HTTP_PROXY=host:port` is common; url::Url needs a scheme to parse it.
    let candidate = if raw.contains("://") {
        raw
    } else {
        format!("http://{raw}")
    };
    url::Url::parse(&candidate).ok()
}

/// Whether `host` is excluded by a `NO_PROXY` list.
///
/// Entries are comma or space separated. `*` excludes everything, and a bare
/// entry matches the host or any parent domain (`example.com` covers
/// `a.example.com`), which is what curl and reqwest do.
fn bypasses_proxy(host: &str, no_proxy: &str) -> bool {
    no_proxy
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|entry| !entry.is_empty())
        .any(|entry| {
            if entry == "*" {
                return true;
            }
            let entry = entry.split('/').next().unwrap_or(entry);
            // A port suffix is not part of the host comparison.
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

/// Ask an HTTP proxy for a CONNECT tunnel and return the opened socket.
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

    // Read the response head only: the body never comes for a tunnel.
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

/// Open the WebSocket, through a proxy when the environment names one.
///
/// The tunnel is established first and then handed to tungstenite's TLS
/// upgrade, so the CONNECT target is the gateway host and the certificate is
/// still checked against that host, not the proxy.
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
    // The tunnel is either TLS-wrapped (wss) or passed through (ws); this call
    // handles both and keeps the return type uniform.
    tokio_tungstenite::client_async_tls_with_config(request, tunnel, None, None)
        .await
        .map_err(|err| anyhow!("{err}"))
}

impl HatchConnection {
    pub async fn connect(ws_url: &str, locale: &str) -> Result<Self> {
        // Everything that can fail here is connectivity or the Noise/WebSocket
        // handshake. Keeping the classification at the boundary avoids tagging
        // every dial, proxy, and handshake error separately.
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
        let message1 = initiator.write_message1();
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
        let (tx, rx) = initiator.split();

        let transport = Arc::new(Mutex::new(Transport {
            tx,
            rx,
            reassembler: Reassembler::new(),
        }));
        let streams: Arc<Mutex<HashMap<i64, mpsc::UnboundedSender<Incoming>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let closed = Arc::new(Mutex::new(None::<String>));
        let last_frame_at = Arc::new(Mutex::new(None::<std::time::Instant>));
        let (frame_tx, mut frame_rx) = mpsc::unbounded_channel::<Vec<u8>>();

        // Reader: decrypt and fan out.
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
                            // The stream ended without an error and without a
                            // Close frame. Silence is still a death, and a `None`
                            // reason here is what let a zombie handle survive in
                            // the cache.
                            *closed.lock().await = Some("gateway ended the stream".to_string());
                            break;
                        }
                    };
                    let data = match message {
                        Message::Binary(data) => data,
                        Message::Close(frame) => {
                            // Record before leaving. A close that leaves the
                            // reason as `None` makes the cached handle look
                            // reusable, and the next request is then sent into
                            // a socket nobody is reading.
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
                    *last_frame_at.lock().await = Some(std::time::Instant::now());
                    let sender = streams.lock().await.get(&frame.stream_id).cloned();
                    if let Some(sender) = sender {
                        let _ = sender.send(Incoming::Frame(frame));
                    }
                }
                let reason = closed.lock().await.clone();
                for (_, sender) in streams.lock().await.drain() {
                    let _ = sender.send(Incoming::Closed(reason.clone()));
                }
            });
        }

        // Writer: seal and send.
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
                                    // The writer is the only path out. Once it
                                    // stops, nothing can be sent, so the handle
                                    // must not keep reading as healthy while
                                    // the reader may still be draining.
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
    ) -> Result<(i64, mpsc::UnboundedReceiver<Incoming>)> {
        // Statement-scoped on purpose: an `if let` scrutinee holds the guard
        // until the block ends, and the block below takes `streams`.
        let closed_reason = { self.closed.lock().await.clone() };
        if let Some(reason) = closed_reason {
            return Err(exit::network(format!(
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

        let (sender, receiver) = mpsc::unbounded_channel();
        {
            let mut streams = self.streams.lock().await;
            // A dropped `Subscription` cannot await this lock to remove its own
            // entry, so the next stream sweeps out entries nobody reads. Without
            // this, each resubscription would leave one behind.
            streams.retain(|_, sender| !sender.is_closed());
            streams.insert(stream_id, sender);
        }
        // The closure can land between the check above and this insert. `close`
        // drains the map, so a stream registered afterwards would never be told
        // and its caller would wait out the timeout on a verdict already known.
        let closed_now = { self.closed.lock().await.clone() };
        if let Some(reason) = closed_now {
            self.streams.lock().await.remove(&stream_id);
            return Err(exit::network(format!(
                "Hatch connection is closed: {reason}"
            )));
        }
        if self.tx_frames.send(envelope).is_err() {
            self.streams.lock().await.remove(&stream_id);
            return Err(exit::network(format!(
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

    /// Same as [`Self::request`] with caller-supplied headers on the wire.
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

        let result = tokio::time::timeout(timeout, async {
            let mut status = 0u32;
            let mut headers = Vec::new();
            let mut chunks: Vec<u8> = Vec::new();
            loop {
                let incoming = receiver.recv().await.ok_or_else(|| {
                    exit::network(format!("Hatch stream {stream_id} ended without a response"))
                })?;
                match incoming {
                    Incoming::Closed(reason) => {
                        return Err(exit::network(format!(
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
                            let ApplicationResponse {
                                status: chunk_status,
                                headers: chunk_headers,
                                body,
                                end_body,
                            } = response;
                            status = chunk_status;
                            headers = chunk_headers;
                            chunks.extend_from_slice(&body);
                            if end_body {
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
                headers,
                body: chunks,
            })
        })
        .await;

        self.streams.lock().await.remove(&stream_id);
        match result {
            Ok(inner) => inner,
            Err(_) => {
                // A timeout has two readings and they need opposite responses.
                // "This route was slow" must leave the shared socket alone: other
                // callers are mid-flight on it, and one slow request aborting
                // their streams is a regression. "The wire is dead" must discard
                // it, or the next call waits out another full timeout. A frame
                // arriving after this request started proves the socket still
                // carries traffic, so the stall was the route's.
                let started = std::time::Instant::now() - timeout;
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

    /// POST a streaming endpoint and collect newline-delimited JSON events until
    /// the deadline or `max_events`. `extra` carries caller headers onto the wire.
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
                // The channel ended because both the reader and `close` are
                // gone. That is a death, not a completed stream: returning the
                // partial events as "what we got" is the same defect this fix
                // exists to remove, one level down.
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
                    // An idle gap is the same failure mode as a stalled unary
                    // request: the wire has gone quiet and will not recover by
                    // itself. Without this, a relay would sit out every later
                    // polling turn on a socket that never answers again.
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

    /// POST a streaming endpoint that stays open, and read it record by record.
    ///
    /// Returns once the gateway has accepted the request, so a refusal is an
    /// error here and not on the first record. Unlike `stream_events`, silence is
    /// normal: it neither ends the subscription nor closes the shared connection.
    /// A caller that cannot wait forever for the answer has to bound this call.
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

    /// Mark the connection dead and release every waiting stream.
    ///
    /// Clearing `streams` alone left the handle in the caller's cache looking
    /// reusable: `closed_reason()` stayed `None`, so the next request reused the
    /// same socket and stalled for the full timeout again. A close is a close,
    /// whether the socket died or the caller dropped it.
    pub async fn close(&self) {
        // Keep a reason the reader or writer already recorded: it is more
        // specific than "closed by client", and it is the one a caller needs.
        let mut slot = self.closed.lock().await;
        if slot.is_none() {
            *slot = Some("closed by client".to_string());
        }
        drop(slot);
        let senders: Vec<_> = self.streams.lock().await.drain().map(|(_, s)| s).collect();
        for sender in senders {
            let _ = sender.send(Incoming::Closed(Some("closed by client".to_string())));
        }
    }

    /// A connection object with no socket behind it.
    ///
    /// `close` and `closed_reason` are pure state, and the reuse decision is the
    /// difference between recovering and wedging forever. Exercising it should
    /// not require a live gateway.
    #[cfg(test)]
    pub fn detached() -> Self {
        // The writer task must exist, or `open_stream` refuses to register a
        // stream at all. Park the receiver in a task that discards frames: that
        // is the shape a live connection has, minus the socket.
        let (tx_frames, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        tokio::spawn(async move { while rx.recv().await.is_some() {} });
        Self {
            locator: "detached".to_string(),
            tx_frames,
            streams: Arc::new(Mutex::new(HashMap::new())),
            next_stream_id: AtomicI64::new(1),
            locale: "en".to_string(),
            closed: Arc::new(Mutex::new(None)),
            last_frame_at: Arc::new(Mutex::new(None)),
        }
    }

    /// A second handle sharing the same socket state.
    ///
    /// The real struct is not `Clone` because two handles to one writer is a
    /// net of its own; the fields are all `Arc`-backed, so a test-only clone
    /// shares state without inviting that in production code.
    #[cfg(test)]
    pub fn clone_for_test(&self) -> Self {
        Self {
            locator: self.locator.clone(),
            tx_frames: self.tx_frames.clone(),
            streams: self.streams.clone(),
            next_stream_id: AtomicI64::new(self.next_stream_id.load(Ordering::SeqCst)),
            locale: self.locale.clone(),
            closed: self.closed.clone(),
            last_frame_at: self.last_frame_at.clone(),
        }
    }

    /// Why this socket died, if it did.
    ///
    /// A connection object outlives its socket: the reader task records a
    /// reason here and every later request fails with "connection is closed".
    /// Callers must consult this before reusing a cached connection, or the
    /// process keeps replaying a dead socket forever.
    pub async fn closed_reason(&self) -> Option<String> {
        self.closed.lock().await.clone()
    }
}

/// An open streaming response, read one record at a time.
pub struct Subscription {
    receiver: mpsc::UnboundedReceiver<Incoming>,
    /// Bytes of the body that are not yet a complete line.
    buffer: Vec<u8>,
}

impl Subscription {
    /// Wait for the next JSON record, however long the stream stays silent.
    ///
    /// The end of the stream is an error, whatever ended it. Dropping the future
    /// before it completes loses nothing: a partial line stays in `buffer`.
    pub async fn next(&mut self) -> Result<serde_json::Value> {
        loop {
            if let Some(record) = take_record(&mut self.buffer) {
                return Ok(record);
            }
            self.receive().await?;
        }
    }

    /// Move one frame into `buffer`.
    async fn receive(&mut self) -> Result<()> {
        let ended = match self.receiver.recv().await {
            Some(Incoming::Frame(frame)) => append_frame(&mut self.buffer, frame.payload),
            Some(Incoming::Closed(reason)) => Err(exit::network(format!(
                "Hatch connection closed during the subscription: {}",
                reason.unwrap_or_else(|| "unknown".to_string())
            ))),
            None => Err(exit::network("the gateway ended the subscription")),
        };
        if !matches!(ended, Ok(false)) {
            // No frame follows the end. Closing the channel makes the next call
            // report that instead of waiting forever.
            self.receiver.close();
        }
        ended.map(|_| ())
    }
}

/// Append one frame of a streaming response to `buffer`, and return whether it
/// was the last one. A refusal or a reset is an error.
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

/// Take the next complete line that is JSON out of `buffer`, dropping the lines
/// before it that are not.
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

/// Never log the admission credential: `auth_token` and `notary_token` are
/// stripped from the locator before it reaches tracing or error text.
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

/// Build the header list for one request.
///
/// Baseline headers first, then the caller's.
///
/// A caller-supplied `x-request-id` still replaces the generated one. Nothing
/// in this client relies on that any more (the relay no longer borrows the id),
/// but the header is caller-facing through `muse raw` and `muse rpc`, and
/// overriding the transport's id is the whole reason those accept headers.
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

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::wire::fields;
    use std::collections::VecDeque;

    fn relay_headers_wire() -> Vec<Header> {
        vec![
            Header::new("museSessionId", "eeb1c4d1-8927-84dd-8037-9a23d2e2b2f0"),
            Header::new("dshSessionId", "ac5f1193-2a35-4be1-9b1c-485620007002"),
            Header::new("dshModel", "deepseek/v4.1-flash-eco"),
        ]
    }

    // Regression: a stall or an explicit close must leave the handle unusable,
    // because the caller decides whether to reuse it from `closed_reason()`. A
    // handle that still reads as healthy after a failure is what made a single
    // dropped socket wedge the whole process: every later request reused it and
    // sat out the full timeout again.
    #[tokio::test]
    async fn a_fresh_connection_is_reusable() {
        let connection = HatchConnection::detached();
        assert!(connection.closed_reason().await.is_none());
    }

    #[tokio::test]
    async fn close_marks_the_connection_dead() {
        let connection = HatchConnection::detached();
        connection.close().await;
        let reason = connection.closed_reason().await;
        assert!(
            reason.is_some(),
            "close() must record a reason, else the cache keeps reusing it"
        );
    }

    #[tokio::test]
    async fn a_closed_connection_refuses_new_streams() {
        let connection = HatchConnection::detached();
        connection.close().await;
        let err = connection
            .open_stream("GET", "/api/ping", Vec::new(), false, SERVICE_DAEMON, &[])
            .await
            .expect_err("a closed connection must not open a stream");
        assert!(
            err.to_string().contains("closed"),
            "the refusal must name the closure: {err}"
        );
    }

    #[tokio::test]
    async fn closing_wakes_a_stream_that_is_waiting() {
        // A request parked on `recv` has to be released when the socket dies;
        // otherwise it waits out the caller's timeout even though the verdict
        // is already known.
        let connection = HatchConnection::detached();
        let (_stream_id, mut receiver) = connection
            .open_stream("GET", "/api/ping", Vec::new(), false, SERVICE_DAEMON, &[])
            .await
            .expect("stream");
        let closer = {
            let connection = connection.clone_for_test();
            tokio::spawn(async move { connection.close().await })
        };
        let seen = tokio::time::timeout(std::time::Duration::from_secs(2), receiver.recv())
            .await
            .expect("close must not wait for the timeout")
            .expect("the stream must be notified");
        assert!(
            matches!(seen, Incoming::Closed(_)),
            "a pending stream must be told the connection closed"
        );
        closer.await.expect("closer task");
    }

    /// A fake Hatch gateway: completes the Noise handshake, then answers (or
    /// deliberately withholds on) request frames. Real sockets, so the test
    /// covers the framing and the reader/writer tasks rather than a mock shape.
    /// The one route the fake gateway never answers on a live socket.
    const SLOW_ROUTE: &str = "/api/always-slow";
    /// The session whose subscriptions the fake gateway refuses.
    pub(crate) const REFUSED_SESSION: &str = "refused";
    /// The session whose first subscription the fake gateway ends at once.
    pub(crate) const DROPPED_SESSION: &str = "dropped";
    /// The session whose subscriptions the fake gateway never answers.
    pub(crate) const STALLED_SESSION: &str = "stalled";
    /// The session whose new message is a reply that history first holds
    /// unfinished.
    pub(crate) const STREAMING_SESSION: &str = "streaming";
    /// The session whose history reads fail after the baseline.
    pub(crate) const FAILING_HISTORY_SESSION: &str = "failing-history";

    pub(crate) struct FakeGateway {
        pub(crate) url: String,
        accepted: Arc<AtomicI64>,
        errors: Arc<Mutex<Vec<String>>>,
    }

    impl FakeGateway {
        pub(crate) async fn start(answer: bool) -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let port = listener.local_addr().expect("addr").port();
            let accepted = Arc::new(AtomicI64::new(0));
            let counter = accepted.clone();
            let errors = Arc::new(Mutex::new(Vec::new()));
            let sink = errors.clone();
            tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        return;
                    };
                    counter.fetch_add(1, Ordering::SeqCst);
                    let sink = sink.clone();
                    tokio::spawn(async move {
                        if let Err(err) = serve(stream, answer).await {
                            sink.lock().await.push(format!("{err:#}"));
                        }
                    });
                }
            });
            Self {
                url: format!("ws://127.0.0.1:{port}/v1/noise"),
                accepted,
                errors,
            }
        }

        fn connections(&self) -> i64 {
            self.accepted.load(Ordering::SeqCst)
        }

        async fn take_errors(&self) -> Vec<String> {
            self.errors.lock().await.clone()
        }
    }

    async fn serve(stream: tokio::net::TcpStream, answer: bool) -> Result<()> {
        use crate::noise::testing::Responder;
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let mut socket = tokio_tungstenite::accept_async(stream).await?;
        let mut responder = Responder::new();
        let message1 = match socket.next().await {
            Some(Ok(Message::Binary(data))) => data,
            other => bail!("fake gateway wanted message1, got {other:?}"),
        };
        responder
            .try_read_message1(&message1)
            .map_err(anyhow::Error::msg)?;
        socket
            .send(Message::Binary(responder.write_message2()))
            .await?;
        let message3 = match socket.next().await {
            Some(Ok(Message::Binary(data))) => data,
            other => bail!("fake gateway wanted message3, got {other:?}"),
        };
        responder
            .try_read_message3(&message3)
            .map_err(anyhow::Error::msg)?;
        // `Responder::split` already returns the responder's pair in (send,
        // receive) order, so each half is used for what it actually does.
        let (mut send, mut receive) = responder.split();
        let mut reassembler = Reassembler::new();
        let mut answered = 0i64;
        let mut history_reads = 0usize;
        let mut subscriber: Option<i64> = None;
        let mut dropped = false;
        let mut history = vec![serde_json::json!({ "event_name": "message.user", "seq": 1 })];
        // What reaches `history`, and when. Set by the first subscription that is
        // not dropped.
        let mut arrivals: Option<VecDeque<(tokio::time::Instant, serde_json::Value)>> = None;

        loop {
            let next = arrivals.as_ref().and_then(|queue| queue.front()).cloned();
            let arrival = async {
                match next {
                    Some((at, event)) => {
                        tokio::time::sleep_until(at).await;
                        event
                    }
                    None => std::future::pending().await,
                }
            };
            let message = tokio::select! {
                message = socket.next() => message,
                event = arrival => {
                    arrivals.as_mut().and_then(VecDeque::pop_front);
                    history.retain(|old| old["seq"] != event["seq"]);
                    history.push(event);
                    // Only the first arrival is announced, as when history lags
                    // behind the notification.
                    if let Some(stream_id) = subscriber.take() {
                        let frame = crate::wire::encode_service_frame_chunk(
                            stream_id,
                            b"{\"event\":\"message.user\"}\n",
                            false,
                        );
                        send_frame(&mut socket, &mut send, &frame).await?;
                    }
                    continue;
                }
            };
            let Some(Ok(message)) = message else {
                break;
            };
            let Message::Binary(data) = message else {
                continue;
            };
            let plain = receive.open(b"", &data).map_err(anyhow::Error::msg)?;
            let Some(assembled) = reassembler.feed(&plain).map_err(anyhow::Error::msg)? else {
                continue;
            };
            // The client sends `ServiceRequest { service = 1 (varint),
            // payload = 2 (bytes) }`, which is the mirror of the response
            // envelope this file decodes elsewhere. Pull the payload by field
            // number instead of reusing the response decoder.
            let mut service_frame: Option<Vec<u8>> = None;
            for (field, value) in crate::wire::fields(&assembled).map_err(anyhow::Error::msg)? {
                if let (2, crate::wire::Field::Bytes(raw)) = (field, value) {
                    service_frame = Some(raw.to_vec());
                }
            }
            let service_frame = service_frame
                .ok_or_else(|| anyhow!("fake gateway: request envelope carried no payload"))?;
            let mut stream_id = 0i64;
            let mut request_path: Option<String> = None;
            let mut request_body = String::new();
            let mut nested: Option<Vec<u8>> = None;
            for (field, value) in crate::wire::fields(&service_frame).map_err(anyhow::Error::msg)? {
                match (field, value) {
                    (1, crate::wire::Field::Varint(raw)) => stream_id = raw as i64,
                    // ApplicationRequest is field 2; its own field 2 is the path,
                    // and field 4 the body.
                    (2, crate::wire::Field::Bytes(raw)) => nested = Some(raw.to_vec()),
                    _ => {}
                }
            }
            if let Some(nested) = nested {
                for (field, value) in crate::wire::fields(&nested).map_err(anyhow::Error::msg)? {
                    match (field, value) {
                        (2, crate::wire::Field::Bytes(raw)) => {
                            request_path = Some(String::from_utf8_lossy(raw).into_owned())
                        }
                        (4, crate::wire::Field::Bytes(raw)) => {
                            request_body = String::from_utf8_lossy(raw).into_owned()
                        }
                        _ => {}
                    }
                }
            }
            if !answer {
                // Withhold on purpose: this is the stall from the issue.
                continue;
            }
            // One path stalls while the rest answer, so a busy socket can be
            // told apart from a dead one.
            if request_path.as_deref() == Some(SLOW_ROUTE) {
                continue;
            }
            let path = request_path.as_deref().unwrap_or_default();
            let subscribes = path == "/chat/subscribe";
            let refuses = subscribes && request_body.contains(REFUSED_SESSION);
            let drops = subscribes && request_body.contains(DROPPED_SESSION) && !dropped;
            if subscribes && !drops {
                arrivals.get_or_insert_with(|| new_message(&request_body));
            }
            if subscribes && request_body.contains(STALLED_SESSION) {
                continue;
            }
            let (status, body, end_body) = match path {
                "/chat/subscribe" if refuses => (403, b"no subscription".to_vec(), true),
                "/chat/subscribe" => (200, Vec::new(), false),
                _ if path.starts_with("/chat/history") => {
                    history_reads += 1;
                    if path.contains(FAILING_HISTORY_SESSION) && history_reads > 1 {
                        (500, b"history unavailable".to_vec(), true)
                    } else {
                        let body = serde_json::json!({ "chat_events": history });
                        (200, body.to_string().into_bytes(), true)
                    }
                }
                _ => (200, br#"{"ok":true,"result":{"pong":true}}"#.to_vec(), true),
            };
            let response = crate::wire::ApplicationResponse {
                status,
                headers: Vec::new(),
                body,
                end_body,
            };
            let frame = crate::wire::encode_service_frame_response(stream_id, &response);
            send_frame(&mut socket, &mut send, &frame).await?;
            answered += 1;
            if !subscribes || refuses {
                continue;
            }
            // The second record is split across two frames.
            for (data, end_body) in [
                (&b"{\"event\":\"res\"}\n{\"event\":\"agent"[..], false),
                (&b".status\"}\n"[..], drops),
            ] {
                let frame = crate::wire::encode_service_frame_chunk(stream_id, data, end_body);
                send_frame(&mut socket, &mut send, &frame).await?;
            }
            dropped |= drops;
            subscriber = (!drops).then_some(stream_id);
        }
        let _ = answered;
        Ok(())
    }

    /// The new message of a session: its versions in history, and when each
    /// replaces the one before.
    fn new_message(request_body: &str) -> VecDeque<(tokio::time::Instant, serde_json::Value)> {
        let after = |ms| tokio::time::Instant::now() + std::time::Duration::from_millis(ms);
        if !request_body.contains(STREAMING_SESSION) {
            let event = serde_json::json!({ "event_name": "message.user", "seq": 2 });
            return VecDeque::from([(after(300), event)]);
        }
        let reply = |status: &str| serde_json::json!({ "event_name": "message.assistant", "seq": 2, "status": status });
        VecDeque::from([
            (after(300), reply("streaming")),
            (after(1800), reply("completed")),
        ])
    }

    async fn send_frame(
        socket: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
        send: &mut CipherState,
        frame: &[u8],
    ) -> Result<()> {
        let envelope = crate::wire::encode_service_response(frame);
        for chunk in split_noise_payload(&envelope).map_err(anyhow::Error::msg)? {
            socket.send(Message::Binary(send.seal(b"", &chunk))).await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_request_against_a_live_gateway_completes() {
        let gateway = FakeGateway::start(true).await;
        let connection = HatchConnection::connect(&gateway.url, "en")
            .await
            .expect("dial");
        let attempted = connection
            .request(
                "POST",
                "/api/ping",
                Some(serde_json::json!({})),
                SERVICE_DAEMON,
                std::time::Duration::from_secs(10),
            )
            .await;
        if attempted.is_err() {
            panic!(
                "ping failed: {attempted:?}; gateway said: {:?}",
                gateway.take_errors().await
            );
        }
        let response = attempted.expect("ping");
        assert_eq!(response.status, 200);
        assert!(response.json().expect("json")["result"]["pong"]
            .as_bool()
            .unwrap());
        assert_eq!(gateway.connections(), 1, "one dial, one socket");
        connection.close().await;
    }

    // The issue in one test: a stalled request used to leave the handle looking
    // healthy, so every later call reused it and sat out another full timeout.
    // Now the stall discards the connection, and the next dial works.
    #[tokio::test]
    async fn a_stalled_request_discards_the_connection_and_the_next_dial_works() {
        let silent = FakeGateway::start(false).await;
        let connection = HatchConnection::connect(&silent.url, "en")
            .await
            .expect("dial");
        let err = connection
            .request(
                "GET",
                "/api/ping",
                None,
                SERVICE_DAEMON,
                std::time::Duration::from_millis(300),
            )
            .await
            .expect_err("a silent gateway must time out");
        assert!(err.to_string().contains("timed out"), "{err}");
        assert!(
            connection.closed_reason().await.is_some(),
            "a timed-out request must invalidate the connection, or the cache reuses it forever"
        );

        // A fresh dial against a gateway that does answer must succeed: proof
        // that the failure is recoverable rather than terminal.
        let live = FakeGateway::start(true).await;
        let fresh = HatchConnection::connect(&live.url, "en")
            .await
            .expect("second dial");
        fresh
            .request(
                "POST",
                "/api/ping",
                Some(serde_json::json!({})),
                SERVICE_DAEMON,
                std::time::Duration::from_secs(10),
            )
            .await
            .expect("ping after recovery");
        fresh.close().await;
    }

    // The reader's `Message::Close` arm is the path under test here: a gateway
    // that says goodbye in the protocol's own words, as opposed to the silent
    // hang-up covered separately.
    #[tokio::test]
    async fn a_gateway_close_frame_is_recorded_with_its_code() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let Ok(mut socket) = tokio_tungstenite::accept_async(stream).await else {
                return;
            };
            use crate::noise::testing::Responder;
            use futures_util::{SinkExt, StreamExt};
            use tokio_tungstenite::tungstenite::Message;
            let mut responder = Responder::new();
            let Some(Ok(Message::Binary(m1))) = socket.next().await else {
                return;
            };
            if responder.try_read_message1(&m1).is_err() {
                return;
            }
            let _ = socket
                .send(Message::Binary(responder.write_message2()))
                .await;
            let Some(Ok(Message::Binary(m3))) = socket.next().await else {
                return;
            };
            if responder.try_read_message3(&m3).is_err() {
                return;
            }
            let _ = socket
                .send(Message::Close(Some(
                    tokio_tungstenite::tungstenite::protocol::CloseFrame {
                        code: tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Normal,
                        reason: "bye".into(),
                    },
                )))
                .await;
        });
        let url = format!("ws://127.0.0.1:{port}/v1/noise");
        let connection = HatchConnection::connect(&url, "en").await.expect("dial");
        assert!(
            connection.closed_reason().await.is_none(),
            "a fresh handshake must look healthy"
        );
        let observed = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(reason) = connection.closed_reason().await {
                    return reason;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the close frame must be observed");
        assert!(
            observed.contains("gateway closed"),
            "the recorded reason must name the close frame: {observed}"
        );
        assert!(
            observed.contains("bye"),
            "the reason should carry the gateway's own text: {observed}"
        );
    }

    // Closing while a request is outstanding must not leave that request
    // waiting out its own timeout, and the verdict it gets must name the
    // closure. A hang here is the original symptom in miniature.
    #[tokio::test]
    async fn a_request_outstanding_at_close_is_released_not_abandoned() {
        let connection = Arc::new(HatchConnection::detached());
        let started = std::time::Instant::now();
        let waiter = {
            let connection = connection.clone();
            tokio::spawn(async move {
                connection
                    .request(
                        "GET",
                        "/api/ping",
                        None,
                        SERVICE_DAEMON,
                        // Long enough that only the close can end it in time.
                        std::time::Duration::from_secs(30),
                    )
                    .await
            })
        };
        // Let the request register its stream, then close.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let closer = {
            let connection = connection.clone();
            tokio::spawn(async move { connection.close().await })
        };
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), waiter)
            .await
            .expect("the outstanding request must be released by the close")
            .expect("waiter task");
        closer.await.expect("closer task");
        let err = outcome.expect_err("the request cannot succeed on a closed connection");
        let text = err.to_string();
        assert!(
            text.contains("closed"),
            "the release must name the closure, got: {text}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "the request must be released promptly, not after its timeout"
        );
    }

    // A gateway that answers the handshake and then hangs up without a Close
    // frame. `source.next()` returning None used to leave `closed` as `None`,
    // so the handle still read as reusable and the next request went into a
    // socket nobody was reading. This is the "silent death" half of the wedge.
    #[tokio::test]
    async fn a_silent_hangup_is_still_recorded() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let Ok(mut socket) = tokio_tungstenite::accept_async(stream).await else {
                return;
            };
            use crate::noise::testing::Responder;
            use futures_util::{SinkExt, StreamExt};
            use tokio_tungstenite::tungstenite::Message;
            let mut responder = Responder::new();
            let Some(Ok(Message::Binary(m1))) = socket.next().await else {
                return;
            };
            if responder.try_read_message1(&m1).is_err() {
                return;
            }
            let _ = socket
                .send(Message::Binary(responder.write_message2()))
                .await;
            let Some(Ok(Message::Binary(m3))) = socket.next().await else {
                return;
            };
            if responder.try_read_message3(&m3).is_err() {
                return;
            }
            // Hang up with no Close frame, which is what a dropped gateway looks like.
            drop(socket);
        });
        let url = format!("ws://127.0.0.1:{port}/v1/noise");
        let connection = HatchConnection::connect(&url, "en").await.expect("dial");
        // Give the reader task a moment to observe the hang-up.
        let observed = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if connection.closed_reason().await.is_some() {
                    return true;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or(false);
        assert!(
            observed,
            "a hang-up without a Close frame must record a reason, or the handle is reused"
        );
    }

    // A stream that goes quiet must invalidate the connection, for the same
    // reason a unary stall does: the relay polls history over this channel, and
    // a silent socket would make every later poll wait out its own timeout.
    #[tokio::test]
    async fn a_silent_stream_discards_the_connection() {
        let connection = HatchConnection::detached();
        let err = connection
            .stream_events(
                "/chat/stream",
                serde_json::json!({}),
                std::time::Duration::from_millis(200),
                8,
                &[],
            )
            .await
            .expect_err("an unanswered stream must not hang forever");
        assert!(
            err.to_string().contains("went silent"),
            "the failure must name the stall: {err}"
        );
        assert!(
            connection.closed_reason().await.is_some(),
            "a silent stream must discard the connection, or every later poll stalls again"
        );
    }

    // Finding from review: a slow route on a busy socket must leave the
    // connection alone. Other callers share it, and closing it aborts their
    // streams — the invalidation is only correct when the wire is silent.
    #[tokio::test]
    async fn a_slow_route_on_a_busy_socket_keeps_the_connection() {
        let busy = FakeGateway::start(true).await;
        let connection = Arc::new(
            HatchConnection::connect(&busy.url, "en")
                .await
                .expect("dial"),
        );
        // Prove the socket carries traffic.
        connection
            .request(
                "POST",
                "/api/ping",
                Some(serde_json::json!({})),
                SERVICE_DAEMON,
                std::time::Duration::from_secs(10),
            )
            .await
            .expect("first ping");

        // A request that will not be answered before its own ceiling, while
        // the same socket keeps answering a different route. That is what a
        // slow route on a healthy connection looks like.
        let slow = {
            let shared = connection.clone();
            tokio::spawn(async move {
                shared
                    .request(
                        "GET",
                        SLOW_ROUTE,
                        None,
                        SERVICE_DAEMON,
                        std::time::Duration::from_millis(500),
                    )
                    .await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        connection
            .request(
                "POST",
                "/api/ping",
                Some(serde_json::json!({})),
                SERVICE_DAEMON,
                std::time::Duration::from_secs(10),
            )
            .await
            .expect("the socket answers other routes during the stall");
        let err = slow
            .await
            .expect("slow task")
            .expect_err("an unanswered route must time out");
        let text = err.to_string();
        assert!(text.contains("timed out"), "{text}");
        // The discriminating sentence: was it judged the route or the wire?
        assert!(
            text.contains("still carrying other traffic"),
            "a busy socket must be judged as a slow route, got: {text}"
        );
        assert!(
            connection.closed_reason().await.is_none(),
            "a slow route must not close the shared socket"
        );
        connection.close().await;
    }

    #[test]
    fn baseline_headers_are_always_present() {
        let headers = merge_headers(true, "ja", &[]);
        let keys: Vec<&str> = headers.iter().map(|h| h.key.as_str()).collect();
        assert!(keys.contains(&"Content-Type"));
        assert!(keys.contains(&"x-request-id"));
        assert!(keys.contains(&"x-app-id"));
        assert!(keys.contains(&"Accept-Language"));
    }

    #[test]
    fn caller_headers_are_appended() {
        let headers = merge_headers(true, "ja", &relay_headers_wire());
        let keys: Vec<&str> = headers.iter().map(|h| h.key.as_str()).collect();
        assert!(keys.contains(&"museSessionId"));
        assert!(keys.contains(&"dshSessionId"));
        assert!(keys.contains(&"dshModel"));
    }

    #[test]
    fn caller_request_id_replaces_the_generated_one() {
        let extra = vec![Header::new("x-request-id", "fixed-id")];
        let headers = merge_headers(true, "ja", &extra);
        let ids: Vec<&str> = headers
            .iter()
            .filter(|h| h.key.eq_ignore_ascii_case("x-request-id"))
            .map(|h| h.value.as_str())
            .collect();
        assert_eq!(ids, vec!["fixed-id"], "exactly one request id");
    }

    // The relay headers have to survive protobuf encoding, not just exist in a
    // Vec. This asserts on the bytes that actually go on the wire.
    #[test]
    fn relay_headers_survive_encoding() {
        let headers = merge_headers(
            true,
            "ja",
            &[
                Header::new("museSessionId", "eeb1c4d1-8927-84dd-8037-9a23d2e2b2f0"),
                Header::new("dshSessionId", "ac5f1193-2a35-4be1-9b1c-485620007002"),
                Header::new("dshModel", "deepseek/v4.1-flash-eco"),
            ],
        );
        let request = ApplicationRequest {
            verb: "POST".to_string(),
            path: "/chat/stream".to_string(),
            headers,
            body: b"{}".to_vec(),
            end_body: true,
        };
        let encoded = request.encode();
        let text = String::from_utf8_lossy(&encoded);

        assert!(text.contains("museSessionId"));
        assert!(text.contains("eeb1c4d1-8927-84dd-8037-9a23d2e2b2f0"));
        assert!(text.contains("dshSessionId"));
        assert!(text.contains("ac5f1193-2a35-4be1-9b1c-485620007002"));
        assert!(text.contains("dshModel"));
        assert!(text.contains("deepseek/v4.1-flash-eco"));
    }

    #[test]
    fn encoded_header_count_matches_the_list() {
        let headers = merge_headers(true, "ja", &relay_headers_wire());
        let expected = headers.len();
        let request = ApplicationRequest {
            verb: "POST".to_string(),
            path: "/chat/stream".to_string(),
            headers,
            body: Vec::new(),
            end_body: true,
        };
        let encoded = request.encode();
        let decoded = fields(&encoded).expect("parse");
        let header_count = decoded.iter().filter(|(field, _)| *field == 3).count();
        assert_eq!(header_count, expected);
    }

    /// Open a subscription on a live fake gateway.
    async fn subscribed(gateway: &FakeGateway) -> (HatchConnection, Subscription) {
        let connection = HatchConnection::connect(&gateway.url, "en")
            .await
            .expect("dial");
        let subscription = connection
            .subscribe("/chat/subscribe", serde_json::json!({}))
            .await
            .expect("subscription");
        (connection, subscription)
    }

    /// A subscription, and a function that feeds it chunks of the body, for the
    /// cases that depend on frame timing. Dropping the function ends the stream.
    pub(crate) fn hand_fed() -> (impl Fn(&str, bool), Subscription) {
        let (sender, receiver) = mpsc::unbounded_channel();
        let feed = move |data: &str, end_body: bool| {
            let payload = FramePayload::BodyChunk {
                data: data.as_bytes().to_vec(),
                end_body,
            };
            sender
                .send(Incoming::Frame(crate::wire::ServiceFrame {
                    stream_id: 1,
                    payload,
                }))
                .expect("an open subscription");
        };
        let subscription = Subscription {
            receiver,
            buffer: Vec::new(),
        };
        (feed, subscription)
    }

    /// The next record, bounded so that a lost one fails instead of hanging.
    async fn next_soon(subscription: &mut Subscription) -> Result<serde_json::Value> {
        tokio::time::timeout(std::time::Duration::from_secs(2), subscription.next())
            .await
            .expect("a record or an error in time")
    }

    // The gateway never ends this stream, so waiting for the end of the body
    // would hang. The second record also arrives split across two frames.
    #[tokio::test]
    async fn a_subscription_yields_records_while_the_stream_is_open() {
        let gateway = FakeGateway::start(true).await;
        let (_connection, mut subscription) = subscribed(&gateway).await;
        let first = next_soon(&mut subscription).await.expect("first record");
        assert_eq!(first["event"], "res");
        let second = next_soon(&mut subscription).await.expect("second record");
        assert_eq!(second["event"], "agent.status");
    }

    #[tokio::test]
    async fn a_refused_subscription_is_an_error() {
        let gateway = FakeGateway::start(true).await;
        let connection = HatchConnection::connect(&gateway.url, "en")
            .await
            .expect("dial");
        let refused = connection
            .subscribe(
                "/chat/subscribe",
                serde_json::json!({ "session_id": REFUSED_SESSION }),
            )
            .await;
        let err = refused.err().expect("refusal");
        let text = err.to_string();
        assert!(text.contains("403"), "{text}");
        assert_eq!(exit::classify(&err), exit::Kind::Api);
    }

    // Other requests share the socket, and silence is all an idle conversation
    // sends.
    #[tokio::test]
    async fn a_silent_subscription_keeps_the_connection() {
        let connection = HatchConnection::detached();
        let waited = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            connection.subscribe("/chat/subscribe", serde_json::json!({})),
        )
        .await;
        assert!(waited.is_err(), "nothing answers a detached connection");
        assert!(connection.closed_reason().await.is_none());
    }

    #[tokio::test]
    async fn cancelling_a_read_keeps_the_partial_record() {
        let (feed, mut subscription) = hand_fed();
        feed("{\"seq\":", false);
        let cancelled =
            tokio::time::timeout(std::time::Duration::from_millis(50), subscription.next()).await;
        assert!(cancelled.is_err(), "half a line is not a record");
        feed("7}\n", false);
        let record = next_soon(&mut subscription).await.expect("record");
        assert_eq!(record["seq"], 7);
    }

    // `feed` stays alive, as it does in the stream map, so only the frame can
    // tell that nothing more will come.
    #[tokio::test]
    async fn the_end_of_the_body_is_an_error_after_the_last_record() {
        let (feed, mut subscription) = hand_fed();
        feed("{\"seq\":7}\n", true);
        let record = next_soon(&mut subscription).await.expect("record");
        assert_eq!(record["seq"], 7);
        assert!(next_soon(&mut subscription).await.is_err());
    }

    #[tokio::test]
    async fn closing_the_connection_ends_a_subscription() {
        let gateway = FakeGateway::start(true).await;
        let (connection, mut subscription) = subscribed(&gateway).await;
        connection.close().await;
        // The records sent before the close are still delivered.
        while next_soon(&mut subscription).await.is_ok() {}
        // The end stays an error on every later call.
        assert!(next_soon(&mut subscription).await.is_err());
    }

    #[tokio::test]
    async fn a_dropped_subscription_leaves_no_stream_behind() {
        let gateway = FakeGateway::start(true).await;
        let (connection, subscription) = subscribed(&gateway).await;
        drop(subscription);
        connection
            .request(
                "POST",
                "/api/ping",
                Some(serde_json::json!({})),
                SERVICE_DAEMON,
                std::time::Duration::from_secs(10),
            )
            .await
            .expect("ping");
        assert!(connection.streams.lock().await.is_empty());
    }
}

/// The proxy decision and the tunnel handshake are the parts of this that can
/// be wrong without a gateway to talk to, so they are tested here.
#[cfg(test)]
mod proxy_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn lookup_from(
        pairs: &'static [(&'static str, &'static str)],
    ) -> impl Fn(&str) -> Option<String> {
        move |name: &str| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.to_string())
        }
    }

    #[test]
    fn no_variable_means_no_proxy() {
        let lookup = lookup_from(&[]);
        assert!(proxy_url_for_host("vm.meta.ai", true, lookup).is_none());
    }

    #[test]
    fn empty_variable_is_ignored() {
        let lookup = lookup_from(&[("HTTPS_PROXY", "   ")]);
        assert!(proxy_url_for_host("vm.meta.ai", true, lookup).is_none());
    }

    #[test]
    fn https_proxy_wins_over_all_proxy() {
        let lookup = lookup_from(&[
            ("HTTPS_PROXY", "http://10.0.0.1:3128"),
            ("ALL_PROXY", "socks5://10.0.0.2:1080"),
        ]);
        let proxy = proxy_url_for_host("vm.meta.ai", true, lookup).expect("proxy");
        assert_eq!(proxy.host_str(), Some("10.0.0.1"));
        assert_eq!(proxy.port(), Some(3128));
    }

    #[test]
    fn a_host_port_without_a_scheme_still_parses() {
        let lookup = lookup_from(&[("https_proxy", "10.0.0.1:8888")]);
        let proxy = proxy_url_for_host("vm.meta.ai", true, lookup).expect("proxy");
        assert_eq!(proxy.port(), Some(8888));
    }

    #[test]
    fn no_proxy_excludes_the_host_and_its_parents() {
        let lookup = lookup_from(&[
            ("HTTPS_PROXY", "http://10.0.0.1:3128"),
            ("NO_PROXY", "vm.meta.ai, muse.ai"),
        ]);
        assert!(proxy_url_for_host("vm.meta.ai", true, &lookup).is_none());
        // A parent entry covers a child host.
        assert!(proxy_url_for_host("api.muse.ai", true, &lookup).is_none());
        // An unrelated host still uses the proxy.
        assert!(proxy_url_for_host("hatch.metaaivm.com", true, &lookup).is_some());
    }

    #[test]
    fn a_plain_http_proxy_does_not_capture_a_secure_dial() {
        let lookup = lookup_from(&[("HTTP_PROXY", "http://10.0.0.1:3128")]);
        assert!(proxy_url_for_host("vm.meta.ai", true, lookup).is_none());
        // ...but a plain ws:// dial may use it.
        let lookup = lookup_from(&[("HTTP_PROXY", "http://10.0.0.1:3128")]);
        assert!(proxy_url_for_host("vm.meta.ai", false, lookup).is_some());
    }

    #[test]
    fn all_proxy_covers_both_schemes() {
        let lookup = lookup_from(&[("ALL_PROXY", "http://10.0.0.1:3128")]);
        let secure = proxy_url_for_host("vm.meta.ai", true, &lookup).expect("proxy");
        assert_eq!(secure.port(), Some(3128));
        assert!(proxy_url_for_host("vm.meta.ai", false, &lookup).is_some());
    }

    #[test]
    fn no_proxy_star_excludes_everything() {
        let lookup = lookup_from(&[("HTTPS_PROXY", "http://10.0.0.1:3128"), ("NO_PROXY", "*")]);
        assert!(proxy_url_for_host("vm.meta.ai", true, lookup).is_none());
    }

    /// Stand up a listener that answers the CONNECT verbatim, then report what
    /// it saw. Nothing here touches a network: the "proxy" is this process.
    async fn fake_proxy(status_line: &'static str) -> (String, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let handle = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut buf = Vec::new();
            let mut byte = [0u8; 1];
            loop {
                socket.read_exact(&mut byte).await.expect("read");
                buf.push(byte[0]);
                if buf.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            socket
                .write_all(format!("HTTP/1.1 {status_line}\r\n\r\n").as_bytes())
                .await
                .expect("write");
            String::from_utf8_lossy(&buf).to_string()
        });
        (format!("http://{addr}"), handle)
    }

    #[tokio::test]
    async fn the_tunnel_asks_for_the_target_host_and_accepts_200() {
        let (proxy_url, handle) = fake_proxy("200 Connection Established").await;
        let proxy = url::Url::parse(&proxy_url).expect("proxy url");
        let stream = open_tunnel(&proxy, "vm.meta.ai:443").await.expect("tunnel");
        drop(stream);
        let seen = handle.await.expect("join");
        assert!(
            seen.contains("CONNECT vm.meta.ai:443 HTTP/1.1"),
            "unexpected CONNECT: {seen}"
        );
    }

    #[tokio::test]
    async fn a_refused_tunnel_is_an_error_naming_the_status() {
        let (proxy_url, handle) = fake_proxy("407 Proxy Authentication Required").await;
        let proxy = url::Url::parse(&proxy_url).expect("proxy url");
        let err = open_tunnel(&proxy, "vm.meta.ai:443")
            .await
            .expect_err("should refuse");
        let text = err.to_string();
        assert!(text.contains("407"), "unexpected error: {text}");
        let _ = handle.await;
    }

    #[tokio::test]
    async fn credentials_in_the_proxy_url_become_a_basic_header() {
        let (proxy_url, handle) = fake_proxy("200 Connection Established").await;
        let with_auth = proxy_url.replace("http://", "http://user:secret@");
        let proxy = url::Url::parse(&with_auth).expect("proxy url");
        let stream = open_tunnel(&proxy, "vm.meta.ai:443").await.expect("tunnel");
        drop(stream);
        let seen = handle.await.expect("join");
        assert!(
            seen.contains("Proxy-Authorization: Basic "),
            "no auth header: {seen}"
        );
        // The value is base64 of user:secret; checking it proves the pair was
        // encoded rather than the wrong field being read.
        use base64::Engine as _;
        let expected = base64::engine::general_purpose::STANDARD.encode("user:secret");
        assert!(
            seen.contains(&expected),
            "wrong credential encoding: {seen}"
        );
    }
}
