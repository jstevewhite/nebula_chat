//! End-to-end coverage for the legacy MCP HTTP+SSE transport.
//!
//! That transport is GET-first and uses two URLs: the client opens the event
//! stream, the server replies with an `endpoint` event naming a *different*
//! URL, and every JSON-RPC message is POSTed there. Nebula previously POSTed
//! straight to the stream URL, which real servers answer with 405 Method Not
//! Allowed, so the transport could never complete a handshake.
//!
//! The fake server below mimics that shape — including answering 405 on a POST
//! to the stream URL — so a regression fails loudly rather than silently
//! degrading.

use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

use tauri_appnebula_lib::mcp::client::McpClient;
use tauri_appnebula_lib::mcp::config::McpTransport;

/// What the fake server observed, so tests can assert on where the client went.
#[derive(Default)]
struct Recorded {
    /// Request targets in arrival order, e.g. "GET /sse", "POST /messages/?...".
    hits: Vec<String>,
    /// True if the client ever POSTed to the stream URL (the old bug).
    posted_to_stream_url: bool,
}

/// A minimal HTTP/1.1 server speaking the legacy MCP SSE dialect.
///
/// Returns its base URL and the shared record of what it saw.
async fn spawn_sse_server(session: &'static str) -> (String, Arc<Mutex<Recorded>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let recorded = Arc::new(Mutex::new(Recorded::default()));

    // The open event stream, once a client has connected to it. Responses to
    // POSTed requests are written back out through this.
    let stream_tx: Arc<Mutex<Option<tokio::net::tcp::OwnedWriteHalf>>> =
        Arc::new(Mutex::new(None));

    let rec = recorded.clone();
    let tx = stream_tx.clone();
    tokio::spawn(async move {
        loop {
            let (socket, _) = match listener.accept().await {
                Ok(v) => v,
                Err(_) => return,
            };
            let rec = rec.clone();
            let tx = tx.clone();
            tokio::spawn(async move {
                let (mut reader, mut writer) = socket.into_split();

                // Read headers (and any body that arrived with them).
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let head_end = loop {
                    match reader.read(&mut chunk).await {
                        Ok(0) => return,
                        Ok(n) => {
                            buf.extend_from_slice(&chunk[..n]);
                            if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                break p + 4;
                            }
                        }
                        Err(_) => return,
                    }
                };

                let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                let mut parts = head.split_whitespace();
                let method = parts.next().unwrap_or("").to_string();
                let path = parts.next().unwrap_or("").to_string();
                rec.lock().await.hits.push(format!("{} {}", method, path));

                if method == "GET" && path.starts_with("/sse") {
                    // Open the stream and immediately advertise the endpoint.
                    let head = "HTTP/1.1 200 OK\r\n\
                                Content-Type: text/event-stream\r\n\
                                Cache-Control: no-cache\r\n\
                                Connection: keep-alive\r\n\r\n";
                    if writer.write_all(head.as_bytes()).await.is_err() {
                        return;
                    }
                    let ev = format!(
                        "event: endpoint\ndata: /messages/?session_id={}\n\n",
                        session
                    );
                    if writer.write_all(ev.as_bytes()).await.is_err() {
                        return;
                    }
                    let _ = writer.flush().await;
                    *tx.lock().await = Some(writer);
                    // Hold the connection open; the client reads from it.
                    let mut sink = [0u8; 1024];
                    while let Ok(n) = reader.read(&mut sink).await {
                        if n == 0 {
                            break;
                        }
                    }
                    return;
                }

                if method == "POST" && path.starts_with("/sse") {
                    // Exactly what a real SSE server does, and the failure the
                    // old client walked into.
                    rec.lock().await.posted_to_stream_url = true;
                    let _ = writer
                        .write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\n\r\n")
                        .await;
                    return;
                }

                if method == "POST" && path.starts_with("/messages/") {
                    // Read the rest of the body if it did not all arrive above.
                    let len = head
                        .lines()
                        .find_map(|l| {
                            let l = l.to_ascii_lowercase();
                            l.strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                        })
                        .unwrap_or(0);
                    let mut body = buf[head_end..].to_vec();
                    while body.len() < len {
                        let mut c = [0u8; 4096];
                        match reader.read(&mut c).await {
                            Ok(0) => break,
                            Ok(n) => body.extend_from_slice(&c[..n]),
                            Err(_) => break,
                        }
                    }

                    // Acknowledge on the POST, answer on the stream — as the
                    // transport specifies.
                    let _ = writer
                        .write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n")
                        .await;

                    let req: serde_json::Value =
                        serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
                    let id = req.get("id").cloned().unwrap_or(serde_json::Value::Null);
                    let resp = serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "ok": true, "echo": req.get("method") }
                    });

                    if let Some(w) = tx.lock().await.as_mut() {
                        let frame = format!("data: {}\n\n", resp);
                        let _ = w.write_all(frame.as_bytes()).await;
                        let _ = w.flush().await;
                    }
                    return;
                }

                let _ = writer
                    .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                    .await;
            });
        }
    });

    (format!("http://{}", addr), recorded)
}

/// The whole point: a request must reach the advertised endpoint and resolve.
#[tokio::test]
async fn sse_transport_posts_to_advertised_endpoint() {
    let (base, recorded) = spawn_sse_server("SESSION123").await;

    let client = McpClient::new(&McpTransport::Sse {
        url: format!("{}/sse", base),
        headers: Default::default(),
    })
    .await
    .expect("client construction");

    let result = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        client.request("ping", None),
    )
    .await
    .expect("request timed out — the endpoint handshake did not complete")
    .expect("request failed");

    assert_eq!(result["ok"], true, "unexpected result payload: {result}");

    let rec = recorded.lock().await;
    assert!(
        !rec.posted_to_stream_url,
        "client POSTed to the stream URL, which real servers answer with 405. Hits: {:?}",
        rec.hits
    );
    assert!(
        rec.hits.iter().any(|h| h.starts_with("GET /sse")),
        "expected the client to open the event stream first. Hits: {:?}",
        rec.hits
    );
    assert!(
        rec.hits
            .iter()
            .any(|h| h.starts_with("POST /messages/") && h.contains("session_id=SESSION123")),
        "expected the POST to go to the advertised endpoint, session id included. Hits: {:?}",
        rec.hits
    );
}

/// `is_connected` should reflect the completed handshake, not merely that a
/// background task was spawned.
#[tokio::test]
async fn sse_transport_reports_connected_only_after_endpoint() {
    let (base, _rec) = spawn_sse_server("S2").await;

    let client = McpClient::new(&McpTransport::Sse {
        url: format!("{}/sse", base),
        headers: Default::default(),
    })
    .await
    .unwrap();

    // Drive one request so the handshake definitely completed.
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        client.request("ping", None),
    )
    .await
    .expect("request timed out")
    .expect("request failed");

    assert!(client.is_connected(), "should be connected after handshake");
}

/// A server that never advertises an endpoint must fail with a clear message
/// rather than hanging forever or posting to the wrong URL.
#[tokio::test]
async fn sse_transport_errors_when_no_endpoint_advertised() {
    // A listener that accepts, opens a stream, and then says nothing.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (socket, _) = match listener.accept().await {
                Ok(v) => v,
                Err(_) => return,
            };
            tokio::spawn(async move {
                let (mut reader, mut writer) = socket.into_split();
                let mut chunk = [0u8; 4096];
                let _ = reader.read(&mut chunk).await;
                let _ = writer
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n: waiting\n\n",
                    )
                    .await;
                let _ = writer.flush().await;
                // Hold open, advertise nothing.
                let mut sink = [0u8; 1024];
                while let Ok(n) = reader.read(&mut sink).await {
                    if n == 0 {
                        break;
                    }
                }
            });
        }
    });

    let client = McpClient::new(&McpTransport::Sse {
        url: format!("http://{}/sse", addr),
        headers: Default::default(),
    })
    .await
    .unwrap();

    let err = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        client.request("ping", None),
    )
    .await
    .expect("should give up on its own rather than hang")
    .expect_err("must not succeed without an endpoint");

    let msg = err.to_string();
    assert!(
        msg.contains("endpoint") || msg.contains("StreamableHttp"),
        "error should explain the missing endpoint, got: {msg}"
    );
}

/// StreamableHttp is the flavour that already worked, so it needs a guard: it
/// must keep posting straight to its configured URL, with no endpoint
/// handshake and no waiting.
#[tokio::test]
async fn streamable_http_posts_directly_to_configured_url() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    let rec = hits.clone();
    tokio::spawn(async move {
        loop {
            let (socket, _) = match listener.accept().await {
                Ok(v) => v,
                Err(_) => return,
            };
            let rec = rec.clone();
            tokio::spawn(async move {
                let (mut reader, mut writer) = socket.into_split();
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let head_end = loop {
                    match reader.read(&mut chunk).await {
                        Ok(0) => return,
                        Ok(n) => {
                            buf.extend_from_slice(&chunk[..n]);
                            if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                break p + 4;
                            }
                        }
                        Err(_) => return,
                    }
                };
                let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                let mut parts = head.split_whitespace();
                let method = parts.next().unwrap_or("").to_string();
                let path = parts.next().unwrap_or("").to_string();
                rec.lock().await.push(format!("{} {}", method, path));

                if method != "POST" {
                    // Only the POST carries the request here; the GET stream is
                    // optional for this flavour.
                    let _ = writer
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n")
                        .await;
                    let mut sink = [0u8; 1024];
                    while let Ok(n) = reader.read(&mut sink).await {
                        if n == 0 {
                            break;
                        }
                    }
                    return;
                }

                let len = head
                    .lines()
                    .find_map(|l| {
                        let l = l.to_ascii_lowercase();
                        l.strip_prefix("content-length:")
                            .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                    })
                    .unwrap_or(0);
                let mut body = buf[head_end..].to_vec();
                while body.len() < len {
                    let mut c = [0u8; 4096];
                    match reader.read(&mut c).await {
                        Ok(0) => break,
                        Ok(n) => body.extend_from_slice(&c[..n]),
                        Err(_) => break,
                    }
                }
                let req: serde_json::Value =
                    serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
                let resp = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": req.get("id").cloned().unwrap_or(serde_json::Value::Null),
                    "result": { "ok": true }
                });
                let payload = resp.to_string();
                let out = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    payload.len(),
                    payload
                );
                let _ = writer.write_all(out.as_bytes()).await;
                let _ = writer.flush().await;
            });
        }
    });

    let client = McpClient::new(&McpTransport::StreamableHttp {
        url: format!("http://{}/mcp", addr),
        headers: Default::default(),
    })
    .await
    .unwrap();

    let result = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        client.request("ping", None),
    )
    .await
    .expect("streamable http must not wait on an endpoint handshake")
    .expect("request failed");

    assert_eq!(result["ok"], true);
    let h = hits.lock().await;
    assert!(
        h.iter().any(|x| x == "POST /mcp"),
        "expected a direct POST to the configured URL. Hits: {:?}",
        h
    );
}
