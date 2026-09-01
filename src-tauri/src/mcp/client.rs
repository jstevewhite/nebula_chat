use crate::mcp::config::McpTransport;
use anyhow::{Context, Result};
use futures::StreamExt;
use reqwest::Client as HttpClient;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{oneshot, Mutex};
use uuid::Uuid;

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    pub id: Option<Value>,
    pub method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    pub id: Option<Value>,
    pub result: Option<Value>,
    pub error: Option<JsonRpcError>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct JsonRpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

#[async_trait::async_trait]
trait Transport: Send + Sync {
    async fn send(&self, req: JsonRpcRequest) -> Result<()>;
    // Synchronous check is preferred to avoid complexity in filters
    fn is_connected(&self) -> bool {
        true
    }
    // Stop the transport and clean up resources
    fn stop(&self) {}
}

#[derive(Debug, Clone, PartialEq)]
pub enum TransportStatus {
    Connected,
    Disconnected(String),
    Reconnecting,
}

struct StdioTransport {
    tx: tokio::sync::mpsc::Sender<JsonRpcRequest>,
    status: Arc<Mutex<TransportStatus>>,
    #[allow(dead_code)] // Logs kept for diagnostics/future UI
    stderr_log: Arc<Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl Transport for StdioTransport {
    async fn send(&self, req: JsonRpcRequest) -> Result<()> {
        if let TransportStatus::Disconnected(reason) = &*self.status.lock().await {
            return Err(anyhow::anyhow!("Transport disconnected: {}", reason));
        }
        self.tx.send(req).await.context("Transport closed")?;
        Ok(())
    }
    fn is_connected(&self) -> bool {
        if let Ok(status) = self.status.try_lock() {
            matches!(*status, TransportStatus::Connected)
        } else {
            !self.tx.is_closed()
        }
    }
}

/// Shared transport for the two HTTP-based MCP flavours, which differ in where
/// JSON-RPC messages are POSTed:
///
/// * **StreamableHttp** posts to the configured URL directly.
/// * **Legacy HTTP+SSE** is GET-first: the client opens the event stream, the
///   server replies with an `endpoint` event naming a *different* URL (usually
///   carrying a session id in its query string), and every message is posted
///   there. Posting to the stream URL itself yields 405 Method Not Allowed.
struct SseTransport {
    url: String,
    client: HttpClient,
    headers: HeaderMap,
    session_id: Arc<Mutex<Option<String>>>,
    /// Where to POST. Seeded with `url` for StreamableHttp; for legacy SSE it
    /// stays `None` until the server's `endpoint` event arrives.
    post_url: Arc<Mutex<Option<String>>>,
    /// Sync mirror of `post_url.is_some()`, so `is_connected` needs no await.
    endpoint_ready: Arc<AtomicBool>,
    /// Woken when `post_url` is populated, so a send issued before the
    /// handshake completes waits rather than failing.
    endpoint_notify: Arc<tokio::sync::Notify>,
    sse_handle: Arc<std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>>,
    pending: Arc<Mutex<HashMap<String, oneshot::Sender<Result<Value>>>>>,
    shutdown_flag: Arc<AtomicBool>,
    disconnected_flag: Arc<AtomicBool>,
    is_streamable_http: bool, // true for StreamableHTTP (NDJSON), false for SSE
}

/// How long a send waits for the legacy-SSE `endpoint` event before giving up.
const ENDPOINT_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

fn build_header_map(headers: &HashMap<String, String>) -> Result<HeaderMap> {
    let mut map = HeaderMap::new();
    for (k, v) in headers {
        let name = HeaderName::from_bytes(k.as_bytes())
            .with_context(|| format!("Invalid header name: '{}'", k))?;
        let value = HeaderValue::from_str(v)
            .with_context(|| format!("Invalid header value for '{}': value is not valid HTTP header text", k))?;
        map.insert(name, value);
    }
    Ok(map)
}

impl SseTransport {
    fn start_sse_loop(&self, session_id_val: Option<String>) {
        let client = self.client.clone();
        let url = self.url.clone();
        let headers = self.headers.clone();
        let pending = self.pending.clone();
        let session_id_str = session_id_val.clone(); // Keep for retries
        let shutdown_flag = self.shutdown_flag.clone();
        let is_streamable_http = self.is_streamable_http;
        let post_url = self.post_url.clone();
        let endpoint_ready = self.endpoint_ready.clone();
        let endpoint_notify = self.endpoint_notify.clone();

        let mut handle_guard = self.sse_handle.lock().unwrap();
        if handle_guard.is_some() {
            return;
        }

        let handle = tokio::spawn(async move {
            let mut retry_delay = std::time::Duration::from_millis(500);
            let max_delay = std::time::Duration::from_secs(15);

            loop {
                // Check if shutdown was requested
                if shutdown_flag.load(Ordering::Relaxed) {
                    tracing::info!("SSE loop stopped by request");
                    return;
                }

                let mut req_builder = client
                    .get(&url)
                    .headers(headers.clone())
                    .header("Accept", "text/event-stream");
                if let Some(sid) = &session_id_str {
                    req_builder = req_builder.header("mcp-session-id", sid);
                }

                match req_builder.send().await {
                    Ok(response) => {
                        if !response.status().is_success() {
                            tracing::error!("SSE connection failed: {}", response.status());
                        } else {
                            tracing::info!("SSE connection established, reading event stream...");
                            // Reset backoff on successful connection
                            retry_delay = std::time::Duration::from_millis(500);

                            let mut event_source = response.bytes_stream();
                            let mut buffer = Vec::new();

                            loop {
                                match event_source.next().await {
                                    Some(Ok(bytes)) => {
                                        tracing::debug!("Received {} bytes from stream", bytes.len());
                                        tracing::debug!("Raw bytes: {:?}", String::from_utf8_lossy(&bytes));
                                        buffer.extend_from_slice(&bytes);

                                        if is_streamable_http {
                                            // StreamableHTTP: hybrid SSE/NDJSON format
                                            // - Lines starting with ":" are SSE comments (keep-alive pings)
                                            // - Lines starting with "data: " contain JSON-RPC responses
                                            // - Plain JSON lines are also supported
                                            while let Some(idx) = buffer.iter().position(|&b| b == b'\n') {
                                                let line_bytes = buffer.drain(0..=idx).collect::<Vec<u8>>();
                                                let line = String::from_utf8_lossy(&line_bytes);
                                                let line = line.trim();

                                                if !line.is_empty() {
                                                    tracing::debug!("StreamableHTTP line: {}", line);

                                                    // Skip SSE metadata lines (comments, event types, etc.)
                                                    if line.starts_with(':') || line.starts_with("event:") || line.starts_with("id:") || line.starts_with("retry:") {
                                                        tracing::trace!("Ignoring SSE metadata: {}", line);
                                                        continue;
                                                    }

                                                    // Extract JSON from SSE data events
                                                    let json_str = if let Some(data) = line.strip_prefix("data: ") {
                                                        data
                                                    } else {
                                                        line
                                                    };

                                                    // Parse JSON-RPC response
                                                    if let Ok(resp) = serde_json::from_str::<JsonRpcResponse>(json_str) {
                                                        tracing::info!("Received JSON-RPC response: id={:?}, has_result={}, has_error={}",
                                                            resp.id, resp.result.is_some(), resp.error.is_some());
                                                        McpClient::handle_response(resp, &pending).await;
                                                    } else {
                                                        tracing::warn!("Failed to parse StreamableHTTP line as JSON-RPC: {}", json_str);
                                                    }
                                                }
                                            }
                                        } else {
                                            // SSE: events are blocks of field lines terminated by
                                            // a blank line. The event *name* matters here, because
                                            // `endpoint` carries the POST URL rather than JSON-RPC.
                                            while let Some(idx) =
                                                buffer.windows(2).position(|w| w == b"\n\n")
                                            {
                                                let event_bytes =
                                                    buffer.drain(0..idx + 2).collect::<Vec<u8>>();
                                                let s = String::from_utf8_lossy(&event_bytes);

                                                let mut event_name: Option<String> = None;
                                                let mut data_lines: Vec<String> = Vec::new();
                                                for line in s.lines() {
                                                    let line = line.trim_end_matches('\r');
                                                    if line.starts_with(':') {
                                                        continue; // comment / keep-alive
                                                    }
                                                    if let Some(v) = line.strip_prefix("event:") {
                                                        event_name = Some(v.trim().to_string());
                                                    } else if let Some(v) = line.strip_prefix("data:") {
                                                        // A single optional space after the colon
                                                        // is part of the framing, not the payload.
                                                        data_lines
                                                            .push(v.strip_prefix(' ').unwrap_or(v).to_string());
                                                    }
                                                }
                                                if data_lines.is_empty() {
                                                    continue;
                                                }
                                                let data = data_lines.join("\n");

                                                if event_name.as_deref() == Some("endpoint") {
                                                    // The POST target, often relative and carrying
                                                    // the session id as a query parameter.
                                                    match reqwest::Url::parse(&url)
                                                        .and_then(|base| base.join(data.trim()))
                                                    {
                                                        Ok(resolved) => {
                                                            tracing::info!(
                                                                "SSE endpoint advertised: {}",
                                                                resolved
                                                            );
                                                            *post_url.lock().await =
                                                                Some(resolved.to_string());
                                                            endpoint_ready
                                                                .store(true, Ordering::Relaxed);
                                                            endpoint_notify.notify_waiters();
                                                        }
                                                        Err(e) => {
                                                            tracing::error!(
                                                                "Unusable endpoint event '{}': {}",
                                                                data,
                                                                e
                                                            );
                                                        }
                                                    }
                                                    continue;
                                                }

                                                tracing::debug!("SSE data payload: {}", data);
                                                if let Ok(resp) =
                                                    serde_json::from_str::<JsonRpcResponse>(&data)
                                                {
                                                    tracing::info!("Received JSON-RPC response: id={:?}, has_result={}, has_error={}",
                                                        resp.id, resp.result.is_some(), resp.error.is_some());
                                                    McpClient::handle_response(resp, &pending).await;
                                                } else {
                                                    tracing::warn!("Failed to parse SSE data as JSON-RPC: {}", data);
                                                }
                                            }
                                        }
                                    }
                                    Some(Err(e)) => {
                                        tracing::warn!("SSE stream error: {}", e);
                                        break; // Break inner loop to reconnect
                                    }
                                    None => {
                                        tracing::warn!("SSE stream ended");
                                        break; // Break inner loop to reconnect
                                    }
                                }
                            }

                            // The endpoint the server named belongs to the
                            // connection that just ended; a reconnect will be
                            // told a new one.
                            if !is_streamable_http {
                                *post_url.lock().await = None;
                                endpoint_ready.store(false, Ordering::Relaxed);
                            }
                        }
                    }
                    Err(e) => {
                        tracing::error!("Failed to connect to SSE endpoint: {}", e);
                    }
                }

                // Delay before retry
                tokio::time::sleep(retry_delay).await;
                retry_delay = std::cmp::min(retry_delay * 2, max_delay);
            }
        });
        *handle_guard = Some(handle);
    }
}

impl SseTransport {
    /// The URL to POST this message to. StreamableHttp posts to the configured
    /// URL; legacy SSE must wait for the server to name its endpoint, which
    /// arrives on the event stream shortly after it opens.
    async fn resolve_post_url(&self) -> Result<String> {
        if self.is_streamable_http {
            return Ok(self.url.clone());
        }

        let deadline = tokio::time::Instant::now() + ENDPOINT_WAIT;
        loop {
            // Register interest before checking, so an endpoint arriving
            // between the check and the wait cannot be missed.
            let notified = self.endpoint_notify.notified();
            if let Some(u) = self.post_url.lock().await.clone() {
                return Ok(u);
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return Err(anyhow::anyhow!(
                    "timed out after {:?} waiting for the MCP `endpoint` event from {}. \
                     The server did not advertise a message endpoint — if it speaks \
                     streamable HTTP rather than SSE, configure it as StreamableHttp.",
                    ENDPOINT_WAIT,
                    self.url
                ));
            }
        }
    }
}

#[async_trait::async_trait]
impl Transport for SseTransport {
    async fn send(&self, req: JsonRpcRequest) -> Result<()> {
        tracing::debug!("Sending JSON-RPC request: method={}, id={:?}", req.method, req.id);
        let client = self.client.clone();
        let session_id_str = {
            let guard = self.session_id.lock().await;
            guard.clone()
        };

        let target = self.resolve_post_url().await?;
        tracing::debug!("POSTing to {}", target);

        let mut req_builder = client
            .post(&target)
            .headers(self.headers.clone())
            .header("Accept", "application/json, text/event-stream")
            .json(&req);
        if let Some(sid) = &session_id_str {
            req_builder = req_builder.header("mcp-session-id", sid);
        }

        // We need to await the response to capture headers
        let response = req_builder.send().await?;

        // Check for session ID in headers
        if let Some(val) = response.headers().get("mcp-session-id") {
            if let Ok(s) = val.to_str() {
                let new_sid = s.to_string();
                tracing::info!("Received mcp-session-id: {}", new_sid);
                let mut guard = self.session_id.lock().await;
                if guard.as_ref() != Some(&new_sid) {
                    *guard = Some(new_sid.clone());
                    // Start/Restart SSE loop
                    tracing::info!("Starting SSE loop with session ID: {}", new_sid);
                    self.start_sse_loop(Some(new_sid));
                }
            }
        } else {
            // Neither flavour requires this header: StreamableHTTP may omit it,
            // and legacy SSE carries the session in the endpoint URL's query
            // string instead.
            tracing::debug!("No mcp-session-id header in POST response from {}", target);
        }

        if response.status().is_success() {
            if let Some(ct) = response.headers().get("content-type") {
                let content_type = ct.to_str().unwrap_or("");
                tracing::debug!("POST response content-type: {}", content_type);

                if content_type.contains("text/event-stream") {
                    // StreamableHTTP: Parse SSE-formatted response from POST body
                    let body_text = response.text().await.unwrap_or_default();

                    if body_text.trim().is_empty() {
                        tracing::debug!("POST response body is empty (response expected via GET SSE)");
                    } else {
                        tracing::debug!("POST response contains SSE data, parsing...");

                        // Parse SSE format: skip metadata lines, extract JSON from data: lines
                        for line in body_text.lines() {
                            let line = line.trim();

                            // Skip SSE metadata lines
                            if line.is_empty() || line.starts_with(':') || line.starts_with("event:")
                                || line.starts_with("id:") || line.starts_with("retry:") {
                                continue;
                            }

                            // Extract JSON from data: lines
                            let json_str = if let Some(data) = line.strip_prefix("data: ") {
                                data
                            } else {
                                line
                            };

                            // Parse JSON-RPC response
                            if let Ok(resp) = serde_json::from_str::<JsonRpcResponse>(json_str) {
                                tracing::info!("Received JSON-RPC response in POST body: id={:?}", resp.id);
                                McpClient::handle_response(resp, &self.pending).await;
                            }
                        }
                    }
                } else if content_type.contains("application/json") {
                    let body_text = response.text().await.unwrap_or_default();

                    // Empty responses are valid for html-streamable (response comes via SSE)
                    if body_text.trim().is_empty() {
                        tracing::debug!("POST response body is empty (response expected via SSE)");
                    } else {
                        tracing::debug!("POST response body: {}",
                            if body_text.len() > 200 { &body_text[..200] } else { &body_text });

                        if let Ok(resp) = serde_json::from_str::<JsonRpcResponse>(&body_text) {
                            tracing::info!("Received JSON-RPC response in POST: id={:?}", resp.id);
                            McpClient::handle_response(resp, &self.pending).await;
                        } else {
                            tracing::warn!("Failed to parse POST response as JSON-RPC. Body: {}",
                                if body_text.len() > 200 { &body_text[..200] } else { &body_text });
                        }
                    }
                }
            } else {
                tracing::debug!("POST response has no content-type header");
            }
        }
        Ok(())
    }

    fn is_connected(&self) -> bool {
        // StreamableHTTP can work via POST request/response without SSE loop
        // Traditional SSE requires an active SSE connection
        if self.is_streamable_http {
            !self.disconnected_flag.load(Ordering::Relaxed)
        } else {
            // The loop is spawned up front, so its handle proves nothing. The
            // endpoint event is what says the server actually completed the
            // SSE handshake.
            self.endpoint_ready.load(Ordering::Relaxed)
                && !self.disconnected_flag.load(Ordering::Relaxed)
        }
    }

    fn stop(&self) {
        // Signal shutdown to the SSE loop
        self.shutdown_flag.store(true, Ordering::Relaxed);
        self.disconnected_flag.store(true, Ordering::Relaxed);
        
        // Abort the current SSE task if it exists
        let mut handle_guard = self.sse_handle.lock().unwrap();
        if let Some(handle) = handle_guard.take() {
            handle.abort();
        }
        
        // Fail all pending requests (async block to handle the await)
        let pending = self.pending.clone();
        tokio::spawn(async move {
            let mut pending_guard = pending.lock().await;
            for (_, sender) in pending_guard.drain() {
                let _ = sender.send(Err(anyhow::anyhow!("Transport disconnected")));
            }
        });
    }
}

pub struct McpClient {
    transport: Arc<dyn Transport>,
    pending: Arc<Mutex<HashMap<String, oneshot::Sender<Result<Value>>>>>,
}

impl McpClient {
    pub async fn new(config: &McpTransport) -> Result<Self> {
        let pending = Arc::new(Mutex::new(
            HashMap::<String, oneshot::Sender<Result<Value>>>::new(),
        ));
        let pending_clone = pending.clone();

        let transport: Arc<dyn Transport> = match config {
            McpTransport::Stdio { command, args, env } => {
                tracing::info!("Starting stdio transport: command={}, args={:?}", command, args);
                let mut cmd = Command::new(command);
                cmd.args(args);
                cmd.envs(env);
                cmd.stdin(Stdio::piped());
                cmd.stdout(Stdio::piped());
                cmd.stderr(Stdio::piped()); // Capture stderr
                // Ensure the child is reaped if we drop the Child handle before
                // wait() completes (e.g. an error path between spawn() and the
                // stdin/stdout takes below would otherwise leak a zombie).
                cmd.kill_on_drop(true);

                let mut child = cmd
                    .spawn()
                    .context(format!("Failed to spawn command: {} with args {:?}", command, args))?;
                
                tracing::info!("Process spawned successfully for command: {}", command);

                let mut stdin = child.stdin.take().context("Failed to open stdin")?;
                let stdout = child.stdout.take().context("Failed to open stdout")?;
                let stderr = child.stderr.take().context("Failed to open stderr")?;

                let (tx, mut rx) = tokio::sync::mpsc::channel::<JsonRpcRequest>(32);
                let status = Arc::new(Mutex::new(TransportStatus::Connected));
                let stderr_log = Arc::new(Mutex::new(Vec::new()));

                // Writer Loop
                tokio::spawn(async move {
                    while let Some(req) = rx.recv().await {
                        if let Ok(json) = serde_json::to_string(&req) {
                            tracing::debug!("Sending to stdio: {}", json);
                            if stdin.write_all(json.as_bytes()).await.is_err() {
                                tracing::error!("Failed to write request to stdin");
                                break;
                            }
                            if stdin.write_all(b"\n").await.is_err() {
                                tracing::error!("Failed to write newline to stdin");
                                break;
                            }
                            // CRITICAL: Flush the stdin buffer to ensure the command receives the data
                            if stdin.flush().await.is_err() {
                                tracing::error!("Failed to flush stdin");
                                break;
                            }
                        }
                    }
                    tracing::info!("Writer loop terminated");
                });

                // Reader Loop
                let pending_monitor = pending_clone.clone();
                tokio::spawn(async move {
                    let reader = BufReader::new(stdout);
                    let mut lines = reader.lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        tracing::debug!("Received from stdio: {}", line);
                        if let Ok(resp) = serde_json::from_str::<JsonRpcResponse>(&line) {
                            Self::handle_response(resp, &pending_monitor).await;
                        } else {
                            tracing::warn!("Failed to parse JSON-RPC response from stdio: {}", line);
                        }
                    }
                    tracing::info!("Reader loop terminated");
                });

                // Stderr Loop
                let stderr_log_clone = stderr_log.clone();
                tokio::spawn(async move {
                    let reader = BufReader::new(stderr);
                    let mut lines = reader.lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        // Log stderr to help debug server issues
                        tracing::debug!("MCP server stderr: {}", line);
                        let mut log = stderr_log_clone.lock().await;
                        if log.len() >= 100 {
                            log.remove(0);
                        } // Keep last 100 lines
                        log.push(line);
                    }
                    tracing::info!("Stderr loop terminated");
                });

                // Exit Monitor
                let status_clone = status.clone();
                let command_name = command.clone();
                tokio::spawn(async move {
                    match child.wait().await {
                        Ok(status) => {
                            tracing::warn!("MCP server process exited: command={}, status={:?}", command_name, status);
                            let mut s = status_clone.lock().await;
                            *s = TransportStatus::Disconnected(format!("Process exited with status: {:?}", status));
                        }
                        Err(e) => {
                            tracing::error!("Failed to wait for MCP server process: {}", e);
                            let mut s = status_clone.lock().await;
                            *s = TransportStatus::Disconnected(format!("Wait error: {}", e));
                        }
                    }
                });

                Arc::new(StdioTransport {
                    tx,
                    status,
                    stderr_log,
                })
            }
            McpTransport::Sse { url, headers } => {
                let client = HttpClient::new();
                let headers = build_header_map(headers)?;
                let session_id = Arc::new(Mutex::new(None));
                let sse_handle = Arc::new(std::sync::Mutex::new(None));
                let shutdown_flag = Arc::new(AtomicBool::new(false));
                let disconnected_flag = Arc::new(AtomicBool::new(false));

                let transport = SseTransport {
                    url: url.clone(),
                    client,
                    headers,
                    session_id,
                    // Unknown until the server's `endpoint` event arrives.
                    post_url: Arc::new(Mutex::new(None)),
                    endpoint_ready: Arc::new(AtomicBool::new(false)),
                    endpoint_notify: Arc::new(tokio::sync::Notify::new()),
                    sse_handle,
                    pending: pending_clone.clone(),
                    shutdown_flag,
                    disconnected_flag,
                    is_streamable_http: false,
                };

                // Legacy SSE is GET-first: the stream has to be open before
                // anything can be sent, because the server names its POST
                // endpoint on that stream.
                transport.start_sse_loop(None);
                Arc::new(transport)
            }
            McpTransport::StreamableHttp { url, headers } => {
                let client = HttpClient::new();
                let headers = build_header_map(headers)?;
                let session_id = Arc::new(Mutex::new(None));
                let sse_handle = Arc::new(std::sync::Mutex::new(None));
                let shutdown_flag = Arc::new(AtomicBool::new(false));
                let disconnected_flag = Arc::new(AtomicBool::new(false));

                Arc::new(SseTransport {
                    url: url.clone(),
                    client,
                    headers,
                    session_id,
                    // StreamableHttp posts to the configured URL directly.
                    post_url: Arc::new(Mutex::new(Some(url.clone()))),
                    endpoint_ready: Arc::new(AtomicBool::new(true)),
                    endpoint_notify: Arc::new(tokio::sync::Notify::new()),
                    sse_handle,
                    pending: pending_clone,
                    shutdown_flag,
                    disconnected_flag,
                    is_streamable_http: true,
                })
            }
        };

        Ok(Self { transport, pending })
    }

    async fn handle_response(
        resp: JsonRpcResponse,
        pending: &Arc<Mutex<HashMap<String, oneshot::Sender<Result<Value>>>>>,
    ) {
        if let Some(id) = resp.id {
            let id_str = match id {
                Value::String(s) => s,
                Value::Number(n) => n.to_string(),
                _ => id.to_string(),
            };

            let mut map = pending.lock().await;
            if let Some(sender) = map.remove(&id_str) {
                if let Some(err) = resp.error {
                    let _ = sender.send(Err(anyhow::anyhow!(
                        "RPC Error {}: {}",
                        err.code,
                        err.message
                    )));
                } else {
                    let _ = sender.send(Ok(resp.result.unwrap_or(Value::Null)));
                }
            }
        }
    }

    pub async fn request(&self, method: &str, params: Option<Value>) -> Result<Value> {
        self.request_with_timeout(std::time::Duration::from_secs(30), method, params)
            .await
    }

    pub async fn request_with_timeout(
        &self,
        timeout: std::time::Duration,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value> {
        let id_val = Uuid::new_v4().to_string();
        let req = JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: Some(Value::String(id_val.clone())),
            method: method.to_string(),
            params,
        };

        let (resp_tx, resp_rx) = oneshot::channel();
        {
            let mut map = self.pending.lock().await;
            map.insert(id_val.clone(), resp_tx);
        }

        if let Err(e) = self.transport.send(req).await {
            let mut map = self.pending.lock().await;
            map.remove(&id_val);
            return Err(anyhow::anyhow!("Transport Error: {}", e));
        }

        struct CancelGuard {
            id: String,
            transport: Arc<dyn Transport>,
            completed: bool,
        }
        impl Drop for CancelGuard {
            fn drop(&mut self) {
                if !self.completed {
                    let id = self.id.clone();
                    let t = self.transport.clone();
                    tokio::spawn(async move {
                        let req = JsonRpcRequest {
                            jsonrpc: "2.0".to_string(),
                            id: None,
                            method: "notifications/cancelled".to_string(),
                            params: Some(json!({"requestId": id})),
                        };
                        let _ = t.send(req).await;
                    });
                }
            }
        }

        let mut guard = CancelGuard {
            id: id_val.clone(),
            transport: self.transport.clone(),
            completed: false,
        };

        match tokio::time::timeout(timeout, resp_rx).await {
            Ok(r) => {
                guard.completed = true;
                r.context("Response channel closed")?
            }
            Err(_) => {
                let mut map = self.pending.lock().await;
                map.remove(&id_val);
                Err(anyhow::anyhow!(
                    "RPC timeout after {:?} ({})",
                    timeout,
                    method
                ))
            }
        }
    }

    pub async fn notify(&self, method: &str, params: Option<Value>) -> Result<()> {
        let req = JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: None,
            method: method.to_string(),
            params,
        };
        self.transport.send(req).await
    }

    pub fn is_connected(&self) -> bool {
        self.transport.is_connected()
    }

    pub fn stop(&self) {
        self.transport.stop();
    }
}
