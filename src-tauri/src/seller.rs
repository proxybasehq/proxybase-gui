use crate::api::BackendClient;
use anyhow::Result;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use tauri::{AppHandle, Emitter, State};
use tokio::sync::{mpsc, Mutex};
use tokio::time::Duration;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpstreamProxy {
    pub address: String,
    pub username: String,
    pub password: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamEvent {
    pub session_id: String,
    pub target_ip: String,
    pub target_port: u16,
    pub route_index: Option<usize>,
}

// ---------------------------------------------------------------------------
// Seller state managed by Tauri
// ---------------------------------------------------------------------------

pub struct SellerState {
    pub shutdown_tx: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}

/// Exponential backoff with ±20% jitter so multiple paths do not reconnect in
/// lockstep after an outage or wake from sleep.
fn jittered_backoff(secs: u64) -> Duration {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let factor = 0.8 + (nanos % 401) as f64 / 1000.0; // 0.8 ..= 1.2
    Duration::from_secs_f64(secs as f64 * factor)
}

impl SellerState {
    pub fn new() -> Self {
        Self {
            shutdown_tx: std::sync::Mutex::new(None),
        }
    }
}

// ---------------------------------------------------------------------------
// Base64 helpers (mirrors CLI)
// ---------------------------------------------------------------------------

fn base64_encode(data: &[u8]) -> String {
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(CHARS[((triple >> 18) & 0x3F) as usize] as char);
        out.push(CHARS[((triple >> 12) & 0x3F) as usize] as char);
        out.push(if chunk.len() > 1 {
            CHARS[((triple >> 6) & 0x3F) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            CHARS[(triple & 0x3F) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn base64_decode(encoded: &str) -> Option<Vec<u8>> {
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::new();
    let mut buf = 0u32;
    let mut bits = 0;
    for &b in encoded.as_bytes() {
        if b == b'=' {
            break;
        }
        let val = CHARS.iter().position(|&c| c == b)? as u32;
        buf = (buf << 6) | val;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// Stream relay (mirrors CLI run_stream_relay)
// ---------------------------------------------------------------------------

async fn run_stream_relay<R: tauri::Runtime + 'static>(
    app_handle: AppHandle<R>,
    target_dest: &str,
    target_ip: &str,
    target_port: u16,
    upstream: Option<&UpstreamProxy>,
    relay_tx: &mpsc::UnboundedSender<Message>,
    mut tcp_rx: mpsc::UnboundedReceiver<Vec<u8>>,
    sid: &str,
) {
    let sid = sid.to_string();
    let using_upstream = upstream.is_some();

    let connect_result: anyhow::Result<(
        Box<dyn tokio::io::AsyncRead + Unpin + Send>,
        Box<dyn tokio::io::AsyncWrite + Unpin + Send>,
    )> = match upstream {
        Some(proxy) => {
            // SOCKS5 connect has NO built-in timeout (Config::default() leaves
            // connect_timeout as None), so a dead/stalling upstream would hold
            // its socket FD forever. Bound the whole handshake like direct TCP.
            match tokio::time::timeout(
                Duration::from_secs(10),
                fast_socks5::client::Socks5Stream::connect_with_password(
                    &proxy.address,
                    target_dest.to_string(),
                    target_port,
                    proxy.username.clone(),
                    proxy.password.clone(),
                    fast_socks5::client::Config::default(),
                ),
            )
            .await
            {
                Ok(Ok(stream)) => {
                    let (r, w) = tokio::io::split(stream);
                    Ok((Box::new(r), Box::new(w)))
                }
                Ok(Err(e)) => Err(anyhow::anyhow!("SOCKS5 upstream connect failed: {:?}", e)),
                Err(_) => Err(anyhow::anyhow!("SOCKS5 upstream connect timed out after 10s")),
            }
        }
        None => {
            match tokio::time::timeout(
                Duration::from_secs(10),
                tokio::net::TcpStream::connect(format!("{}:{}", target_ip, target_port)),
            )
            .await
            {
                Ok(Ok(tcp)) => {
                    let (r, w) = tokio::io::split(tcp);
                    Ok((Box::new(r), Box::new(w)))
                }
                Ok(Err(e)) => Err(anyhow::anyhow!("TCP connect failed: {}", e)),
                Err(_) => Err(anyhow::anyhow!("TCP connect timed out after 10s")),
            }
        }
    };

    let (mut tcp_r, mut tcp_w) = match connect_result {
        Ok(streams) => streams,
        Err(e) => {
            let _ = app_handle.emit(
                "seller:stream-error",
                serde_json::json!({
                    "session_id": sid,
                    "target": format!("{}:{}", target_ip, target_port),
                    "error": format!("{}/{}:{} — {}", target_dest, target_ip, target_port, e),
                    "upstream": using_upstream,
                }),
            );
            return;
        }
    };

    let tx2 = relay_tx.clone();
    let sid2 = sid.clone();
    const IDLE_TIMEOUT: Duration = Duration::from_secs(60);

    // True inactivity timeout: traffic in either direction resets the clock.
    // (A hard cap would silently kill long-lived buyer sessions after 60s; an
    // idle timeout still closes abandoned probe/keep-alive connections so FDs
    // cannot accumulate.)
    let deadline = Arc::new(std::sync::Mutex::new(
        tokio::time::Instant::now() + IDLE_TIMEOUT,
    ));

    let tcp_to_ws = {
        let deadline = deadline.clone();
        async move {
            let mut buf = vec![0u8; 8192];
            loop {
                match tokio::io::AsyncReadExt::read(&mut tcp_r, &mut buf).await {
                    Ok(0) => break,
                    Ok(n) => {
                        *deadline.lock().unwrap() = tokio::time::Instant::now() + IDLE_TIMEOUT;
                        let enc = base64_encode(&buf[..n]);
                        let m = serde_json::json!({
                            "type": "relay_response",
                            "session_id": &sid2,
                            "data": enc
                        });
                        if tx2
                            .send(Message::Text(serde_json::to_string(&m).unwrap_or_default().into()))
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        }
    };

    let ws_to_tcp = {
        let deadline = deadline.clone();
        async move {
            while let Some(data) = tcp_rx.recv().await {
                *deadline.lock().unwrap() = tokio::time::Instant::now() + IDLE_TIMEOUT;
                if tokio::io::AsyncWriteExt::write_all(&mut tcp_w, &data)
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }
    };

    // Sleep until the current idle deadline, re-checking it on each wake so
    // any traffic keeps the relay alive indefinitely.
    let idle_waiter = {
        let deadline = deadline.clone();
        async move {
            loop {
                let next = *deadline.lock().unwrap();
                if tokio::time::Instant::now() >= next {
                    break;
                }
                tokio::time::sleep_until(next).await;
            }
        }
    };

    tokio::select! {
        _ = tcp_to_ws => {}
        _ = ws_to_tcp => {}
        _ = idle_waiter => {
            eprintln!("[RELAY {}] Idle timeout — closing", sid);
        }
    }
    // tx2 was moved into `tcp_to_ws` and is dropped with it when the select
    // completes, releasing the relay channel clone this relay held.
}

// ---------------------------------------------------------------------------
// Seller: per-path WebSocket connections
// ---------------------------------------------------------------------------

fn percent_encode(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.' || b == b'~' {
                format!("{}", b as char)
            } else {
                format!("%{:02X}", b)
            }
        })
        .collect()
}

fn build_paths(
    upstreams: &[UpstreamProxy],
    include_direct: bool,
) -> Vec<(String, Option<UpstreamProxy>)> {
    let mut paths: Vec<(String, Option<UpstreamProxy>)> = Vec::new();
    if include_direct {
        paths.push(("direct".to_string(), None));
    }
    for (i, u) in upstreams.iter().enumerate() {
        paths.push((format!("upstream_{}", i), Some(u.clone())));
    }
    paths
}

fn validate_seller_paths(upstreams: &[UpstreamProxy], include_direct: bool) -> Result<()> {
    if !include_direct && upstreams.is_empty() {
        anyhow::bail!("At least one upstream proxy is required when direct mode is disabled");
    }
    Ok(())
}

pub async fn run_seller_ws_loop<R: tauri::Runtime + 'static>(
    app_handle: AppHandle<R>,
    backend_url: String,
    upstreams: Vec<UpstreamProxy>,
    include_direct: bool,
    shutdown_rx: tokio::sync::oneshot::Receiver<()>,
) -> Result<()> {
    validate_seller_paths(&upstreams, include_direct)?;
    let paths = build_paths(&upstreams, include_direct);
    let base_url = backend_url.clone();

    let path_ids: Vec<String> = paths.iter().map(|(id, _)| id.clone()).collect();
    let _ = app_handle.emit(
        "seller:connected",
        format!("Starting {} path(s): {:?}", paths.len(), path_ids),
    );

    // One token shared by every path: cancelling it stops active WS
    // connections immediately and aborts their relay tasks, so a stopped
    // seller can never linger (or stack another loop on restart).
    let cancel = CancellationToken::new();

    let mut handles = Vec::new();

    if paths.len() <= 1 {
        for (path_id, upstream) in paths {
            let app = app_handle.clone();
            let url = base_url.clone();
            let child_cancel = cancel.clone();
            handles.push(tokio::spawn(async move {
                run_single_path_loop(app, &url, &path_id, upstream.as_ref(), child_cancel).await;
            }));
        }
    } else {
        let shards = libproxybase::network::seller_protocol::shard_paths(&paths, 16);
        for (idx, shard) in shards.into_iter().enumerate() {
            let tunnel_id = format!("tunnel_{}", idx);
            let app = app_handle.clone();
            let url = base_url.clone();
            let child_cancel = cancel.clone();
            handles.push(tokio::spawn(async move {
                run_multiplexed_tunnel_loop(app, &url, &tunnel_id, shard, child_cancel).await;
            }));
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    // Wait for external shutdown signal before stopping children
    let _ = shutdown_rx.await;
    cancel.cancel();

    // Give children a moment to tear down cleanly; abort anything stubborn.
    for handle in &mut handles {
        if tokio::time::timeout(Duration::from_secs(5), &mut *handle).await.is_err() {
            handle.abort();
            let _ = handle.await;
        }
    }
    let _ = app_handle.emit("seller:disconnected", "Seller stopped by user");
    Ok(())
}

async fn run_single_path_loop<R: tauri::Runtime + 'static>(
    app_handle: AppHandle<R>,
    backend_url: &str,
    path_id: &str,
    upstream: Option<&UpstreamProxy>,
    shutdown: CancellationToken,
) {
    let upstream_owned = upstream.cloned();
    let pid = path_id.to_string();
    let mut backoff_secs = 1u64;

    loop {
        let client = BackendClient::new(backend_url);
        let token = client.token().unwrap_or("").to_string();
        let ws_base = backend_url
            .replace("https://", "wss://")
            .replace("http://", "ws://");
        let ws_url = format!(
            "{}/v2/ws/seller?token={}",
            ws_base,
            percent_encode(&token)
        );

        let app = app_handle.clone();
        let up = upstream_owned.clone();
        let p = pid.clone();
        let cancel = shutdown.clone();

        match try_single_path_connection(app.clone(), &ws_url, &token, &p, up.as_ref(), cancel).await {
            Ok(()) => {
                backoff_secs = 1;
                let _ = app.emit(
                    "seller:disconnected",
                    format!("[{}] Disconnected. Reconnecting...", p),
                );
            }
            Err(e) if e.contains("AUTH_EXPIRED") || e.contains("401") => {
                let _ = app.emit(
                    "seller:reconnecting",
                    format!("[{}] Token expired. Re-authenticating...", p),
                );
                let reauth_result = crate::commands::reauth(backend_url).await;
                if reauth_result.is_ok() {
                    backoff_secs = 1;
                    let _ = app.emit("seller:connected", format!("[{}] Re-authenticated", p));
                } else {
                    let err = reauth_result.unwrap_err();
                    let msg = if err.contains("wrong password") || err.contains("Failed to load wallet") {
                        let _ = app.emit("seller:needs-password", &p);
                        format!("[{}] Wallet password required — enter password in app and restart seller", p)
                    } else {
                        format!("[{}] Re-auth failed: {}", p, err)
                    };
                    let _ = app.emit("seller:error", &msg);
                    tokio::select! {
                        _ = shutdown.cancelled() => return,
                        _ = tokio::time::sleep(jittered_backoff(backoff_secs)) => {}
                    }
                    backoff_secs = (backoff_secs * 2).min(60);
                }
            }
            Err(e) => {
                let _ = app.emit(
                    "seller:error",
                    format!("[{}] {} — retrying in {}s", p, e, backoff_secs),
                );
                tokio::select! {
                    _ = shutdown.cancelled() => return,
                    _ = tokio::time::sleep(jittered_backoff(backoff_secs)) => {}
                }
                backoff_secs = (backoff_secs * 2).min(60);
            }
        }

        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = tokio::time::sleep(Duration::from_millis(100)) => {}
        }
    }
}

/// Abort the WS write-drain task and every spawned relay task. Called on every
/// exit path so orphaned sockets/tasks can never outlive the path connection.
fn abort_path_tasks(
    relay_drain: &tokio::task::JoinHandle<()>,
    relay_tasks: &[tokio::task::JoinHandle<()>],
) {
    relay_drain.abort();
    for h in relay_tasks {
        h.abort();
    }
}

async fn try_single_path_connection<R: tauri::Runtime + 'static>(
    app_handle: AppHandle<R>,
    ws_url: &str,
    token: &str,
    path_id: &str,
    upstream: Option<&UpstreamProxy>,
    shutdown: CancellationToken,
) -> Result<(), String> {
    if token.is_empty() {
        return Err("No session token — please login first.".to_string());
    }

    // Bound the whole WS handshake (TCP + TLS + HTTP upgrade). The backend can
    // stall at any stage; without a timeout the path loop wedges with a socket
    // held open forever.
    //
    // Never include `ws_url` in these errors: it carries `?token=...` and the
    // strings are emitted to the frontend and written to logs.
    let (ws, _) = tokio::time::timeout(Duration::from_secs(15), connect_async(ws_url))
        .await
        .map_err(|_| "WS connect: timed out after 15s".to_string())?
        .map_err(|e| format!("WS connect: {}", e))?;

    let (mut ws_sink, mut ws_stream) = ws.split();

    // 1. Send auth token
    ws_sink
        .send(Message::Text(token.to_string().into()))
        .await
        .map_err(|e| format!("Send auth: {}", e))?;

    // 2. Send path_info
    let path_info = serde_json::json!({"type": "path_info", "path_id": path_id});
    ws_sink
        .send(Message::Text(serde_json::to_string(&path_info).unwrap_or_default().into()))
        .await
        .map_err(|e| format!("Send path_info: {}", e))?;

    let _ = app_handle.emit("seller:connected", format!("[{}] Connected", path_id));

    let (relay_tx, mut relay_rx) = mpsc::unbounded_channel::<Message>();
    let active: Arc<Mutex<HashMap<String, mpsc::UnboundedSender<Vec<u8>>>>> =
        Arc::new(Mutex::new(HashMap::new()));

    let relay_drain = tokio::spawn(async move {
        while let Some(msg) = relay_rx.recv().await {
            if ws_sink.send(msg).await.is_err() {
                break;
            }
        }
    });

    // Handles to every relay task spawned below; aborted together with the
    // path connection so a hung SOCKS5/direct connect cannot leak a socket.
    let mut relay_tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();

    let mut ping_tick = tokio::time::interval(Duration::from_secs(20));
    let mut heartbeat_tick = tokio::time::interval(Duration::from_secs(15));
    let mut watchdog = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(90),
        Duration::from_secs(90),
    );
    let upstream_owned = upstream.cloned();
    const MAX_STREAMS: usize = 100;

    loop {
        tokio::select! {
            _ = shutdown.cancelled() => {
                // Stop requested while connected — tear down immediately.
                abort_path_tasks(&relay_drain, &relay_tasks);
                return Ok(());
            }
            _ = watchdog.tick() => {
                // 90s silence — connection dead
                abort_path_tasks(&relay_drain, &relay_tasks);
                return Err("Connection watchdog: no message in 90s".to_string());
            }
            _ = ping_tick.tick() => {
                let _ = relay_tx.send(Message::Ping(vec![].into()));
            }
            _ = heartbeat_tick.tick() => {
                let count = active.lock().await.len() as u32;
                let hb = serde_json::json!({
                    "type": "heartbeat",
                    "active_streams": count,
                    "version": "0.1.0"
                });
                let _ = relay_tx.send(Message::Text(serde_json::to_string(&hb).unwrap_or_default().into()));
            }
            msg = ws_stream.next() => {
                watchdog.reset();
                match msg {
                    Some(Ok(Message::Text(text))) => {
                        let p: serde_json::Value = match serde_json::from_str(&text) {
                            Ok(v) => v,
                            Err(_) => continue,
                        };
                        if p.get("error").and_then(|v| v.as_str()) == Some("invalid_token") {
                            abort_path_tasks(&relay_drain, &relay_tasks);
                            return Err("AUTH_EXPIRED".to_string());
                        }
                        match p.get("type").and_then(|v| v.as_str()) {
                            Some("relay_data") => {
                                if let Some(enc) = p.get("data").and_then(|v| v.as_str()) {
                                    if let Some(dec) = base64_decode(enc) {
                                        let streams = active.lock().await;
                                        let sid = p.get("session_id").and_then(|v| v.as_str()).unwrap_or("");
                                        // Unknown sid: the stream ended on our side before the
                                        // backend learned about it. Drop — sending to an
                                        // arbitrary other stream would corrupt its traffic.
                                        if let Some(s) = streams.get(sid) {
                                            let _ = s.send(dec);
                                        }
                                    }
                                }
                            }
                            Some("stream_close") => {
                                let sid = p.get("session_id").and_then(|v| v.as_str()).unwrap_or("");
                                active.lock().await.remove(sid);
                            }
                            Some("stream_open") => {
                                // Enforce concurrent stream limit
                                if active.lock().await.len() >= MAX_STREAMS {
                                    continue;
                                }
                                let sid = p.get("session_id").and_then(|v| v.as_str()).unwrap_or("?").to_string();
                                let tip = p.get("target_ip").and_then(|v| v.as_str()).unwrap_or("127.0.0.1").to_string();
                                let tport = p.get("target_port").and_then(|v| v.as_u64()).unwrap_or(443) as u16;
                                let thost = p.get("target_host").and_then(|v| v.as_str()).map(|s| s.to_string());
                                let dest = thost.unwrap_or_else(|| tip.clone());

                                let (tcp_tx, tcp_rx) = mpsc::unbounded_channel::<Vec<u8>>();
                                active.lock().await.insert(sid.clone(), tcp_tx);

                                if !sid.starts_with("probe_") {
                                    let _ = app_handle.emit(
                                        "seller:stream-open",
                                        StreamEvent {
                                            session_id: sid.clone(),
                                            target_ip: tip.clone(),
                                            target_port: tport,
                                            route_index: None,
                                        },
                                    );
                                }

                                let app_cloned = app_handle.clone();
                                let up_cloned = upstream_owned.clone();
                                let sid_cloned = sid.clone();
                                let active_cloned = active.clone();
                                let tx_cloned = relay_tx.clone();

                                let handle = tokio::spawn(async move {
                                    run_stream_relay(
                                        app_cloned.clone(),
                                        &dest,
                                        &tip,
                                        tport,
                                        up_cloned.as_ref(),
                                        &tx_cloned,
                                        tcp_rx,
                                        &sid_cloned,
                                    ).await;

                                    active_cloned.lock().await.remove(&sid_cloned);
                                    if !sid_cloned.starts_with("probe_") {
                                        let _ = app_cloned.emit("seller:stream-closed", &sid_cloned);
                                    }
                                });
                                relay_tasks.push(handle);
                            }
                            _ => {}
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        let _ = relay_tx.send(Message::Pong(payload));
                    }
                    Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(Message::Close(_))) | None => {
                        abort_path_tasks(&relay_drain, &relay_tasks);
                        return Ok(());
                    }
                    Some(Err(e)) => {
                        abort_path_tasks(&relay_drain, &relay_tasks);
                        return Err(format!("WS read error: {}", e));
                    }
                    _ => {}
                }
            }
        }
    }
}

async fn run_multiplexed_tunnel_loop<R: tauri::Runtime + 'static>(
    app_handle: AppHandle<R>,
    backend_url: &str,
    tunnel_id: &str,
    paths: Vec<(String, Option<UpstreamProxy>)>,
    shutdown: CancellationToken,
) {
    let path_map: Arc<HashMap<String, Option<UpstreamProxy>>> =
        Arc::new(paths.into_iter().collect());
    let path_ids: Vec<String> = path_map.keys().cloned().collect();
    let tid = tunnel_id.to_string();
    let mut backoff_secs = 1u64;

    loop {
        let client = BackendClient::new(backend_url);
        let token = client.token().unwrap_or("").to_string();
        let ws_base = backend_url
            .replace("https://", "wss://")
            .replace("http://", "ws://");
        let ws_url = format!(
            "{}/v2/ws/seller?token={}",
            ws_base,
            percent_encode(&token)
        );

        let app = app_handle.clone();
        let p_map = path_map.clone();
        let p_ids = path_ids.clone();
        let t = tid.clone();
        let cancel = shutdown.clone();

        match try_multiplexed_tunnel_connection(
            app.clone(),
            &ws_url,
            &token,
            &t,
            &p_ids,
            p_map.clone(),
            cancel,
        )
        .await
        {
            Ok(()) => {
                backoff_secs = 1;
                let _ = app.emit(
                    "seller:disconnected",
                    format!("[{}] Multiplexed tunnel disconnected. Reconnecting...", t),
                );
            }
            Err(e) if e.contains("AUTH_EXPIRED") || e.contains("401") => {
                let _ = app.emit(
                    "seller:reconnecting",
                    format!("[{}] Token expired. Re-authenticating...", t),
                );
                let reauth_result = crate::commands::reauth(backend_url).await;
                if reauth_result.is_ok() {
                    backoff_secs = 1;
                    let _ = app.emit("seller:connected", format!("[{}] Re-authenticated", t));
                } else {
                    let err = reauth_result.unwrap_err();
                    let msg = if err.contains("wrong password") || err.contains("Failed to load wallet") {
                        let _ = app.emit("seller:needs-password", &t);
                        format!(
                            "[{}] Wallet password required — enter password in app and restart seller",
                            t
                        )
                    } else {
                        format!("[{}] Re-auth failed: {}", t, err)
                    };
                    let _ = app.emit("seller:error", &msg);
                    tokio::select! {
                        _ = shutdown.cancelled() => return,
                        _ = tokio::time::sleep(jittered_backoff(backoff_secs)) => {}
                    }
                    backoff_secs = (backoff_secs * 2).min(60);
                }
            }
            Err(e) if e.contains("MULTIPLEX_UNSUPPORTED") => {
                let _ = app.emit(
                    "seller:reconnecting",
                    format!(
                        "[{}] Multiplexing unsupported by backend — falling back to single-path connections",
                        t
                    ),
                );
                let mut fallback_handles = Vec::new();
                for (path_id, upstream) in path_map.iter() {
                    let a = app.clone();
                    let u = upstream.clone();
                    let p = path_id.clone();
                    let b = backend_url.to_string();
                    let c = shutdown.clone();
                    fallback_handles.push(tokio::spawn(async move {
                        run_single_path_loop(a, &b, &p, u.as_ref(), c).await;
                    }));
                }
                for handle in &mut fallback_handles {
                    let _ = handle.await;
                }
                return;
            }
            Err(e) => {
                let _ = app.emit(
                    "seller:error",
                    format!("[{}] {} — retrying in {}s", t, e, backoff_secs),
                );
                tokio::select! {
                    _ = shutdown.cancelled() => return,
                    _ = tokio::time::sleep(jittered_backoff(backoff_secs)) => {}
                }
                backoff_secs = (backoff_secs * 2).min(60);
            }
        }

        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = tokio::time::sleep(Duration::from_millis(100)) => {}
        }
    }
}

async fn try_multiplexed_tunnel_connection<R: tauri::Runtime + 'static>(
    app_handle: AppHandle<R>,
    ws_url: &str,
    token: &str,
    tunnel_id: &str,
    path_ids: &[String],
    path_map: Arc<HashMap<String, Option<UpstreamProxy>>>,
    shutdown: CancellationToken,
) -> Result<(), String> {
    if token.is_empty() {
        return Err("No session token — please login first.".to_string());
    }

    // Do not include `ws_url` in errors — it contains the session token.
    let (ws, _) = tokio::time::timeout(Duration::from_secs(15), connect_async(ws_url))
        .await
        .map_err(|_| "WS connect: timed out after 15s".to_string())?
        .map_err(|e| format!("WS connect: {}", e))?;

    let (mut ws_sink, mut ws_stream) = ws.split();

    // 1. Send auth token
    ws_sink
        .send(Message::Text(token.to_string().into()))
        .await
        .map_err(|e| format!("Send auth: {}", e))?;

    // 2. Send register_multiplex
    let reg_msg = serde_json::json!({
        "type": "register_multiplex",
        "tunnel_id": tunnel_id,
        "paths": path_ids,
    });
    ws_sink
        .send(Message::Text(
            serde_json::to_string(&reg_msg).unwrap_or_default().into(),
        ))
        .await
        .map_err(|e| format!("Send register_multiplex: {}", e))?;

    // Wait up to 3s for register_multiplex_ack
    let mut ack_received = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_secs(1), ws_stream.next()).await {
            Ok(Some(Ok(Message::Text(txt)))) => {
                if let Ok(p) = serde_json::from_str::<serde_json::Value>(&txt) {
                    if p.get("type").and_then(|v| v.as_str()) == Some("register_multiplex_ack") {
                        ack_received = true;
                        break;
                    } else if p.get("error").and_then(|v| v.as_str()) == Some("invalid_token") {
                        return Err("AUTH_EXPIRED".to_string());
                    }
                }
            }
            Ok(Some(Ok(Message::Ping(data)))) => {
                let _ = ws_sink.send(Message::Pong(data)).await;
            }
            Ok(Some(Ok(_))) => {}
            _ => {}
        }
    }

    if !ack_received {
        return Err("MULTIPLEX_UNSUPPORTED".to_string());
    }

    let _ = app_handle.emit(
        "seller:connected",
        format!(
            "[{}] Multiplexed tunnel connected ({} paths)",
            tunnel_id,
            path_ids.len()
        ),
    );

    let (relay_tx, mut relay_rx) = mpsc::unbounded_channel::<Message>();
    let active: Arc<Mutex<HashMap<String, mpsc::UnboundedSender<Vec<u8>>>>> =
        Arc::new(Mutex::new(HashMap::new()));

    let relay_drain = tokio::spawn(async move {
        while let Some(msg) = relay_rx.recv().await {
            if ws_sink.send(msg).await.is_err() {
                break;
            }
        }
    });

    let mut relay_tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();
    let mut ping_tick = tokio::time::interval(Duration::from_secs(20));
    let mut heartbeat_tick = tokio::time::interval(Duration::from_secs(15));
    let mut watchdog = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(90),
        Duration::from_secs(90),
    );
    const MAX_STREAMS: usize = 2000;

    loop {
        tokio::select! {
            _ = shutdown.cancelled() => {
                abort_path_tasks(&relay_drain, &relay_tasks);
                return Ok(());
            }
            _ = watchdog.tick() => {
                abort_path_tasks(&relay_drain, &relay_tasks);
                return Err("Connection watchdog: no message in 90s".to_string());
            }
            _ = ping_tick.tick() => {
                let _ = relay_tx.send(Message::Ping(vec![].into()));
            }
            _ = heartbeat_tick.tick() => {
                let count = active.lock().await.len() as u32;
                let hb = serde_json::json!({
                    "type": "multiplex_heartbeat",
                    "tunnel_id": tunnel_id,
                    "active_streams": count,
                    "version": "0.1.0"
                });
                let _ = relay_tx.send(Message::Text(serde_json::to_string(&hb).unwrap_or_default().into()));
            }
            msg = ws_stream.next() => {
                watchdog.reset();
                match msg {
                    Some(Ok(Message::Text(text))) => {
                        let p: serde_json::Value = match serde_json::from_str(&text) {
                            Ok(v) => v,
                            Err(_) => continue,
                        };
                        if p.get("error").and_then(|v| v.as_str()) == Some("invalid_token") {
                            abort_path_tasks(&relay_drain, &relay_tasks);
                            return Err("AUTH_EXPIRED".to_string());
                        }
                        match p.get("type").and_then(|v| v.as_str()) {
                            Some("relay_data") => {
                                if let Some(enc) = p.get("data").and_then(|v| v.as_str()) {
                                    if let Some(dec) = base64_decode(enc) {
                                        let streams = active.lock().await;
                                        let sid = p.get("session_id").and_then(|v| v.as_str()).unwrap_or("");
                                        if let Some(s) = streams.get(sid) {
                                            let _ = s.send(dec);
                                        }
                                    }
                                }
                            }
                            Some("stream_close") => {
                                let sid = p.get("session_id").and_then(|v| v.as_str()).unwrap_or("");
                                active.lock().await.remove(sid);
                            }
                            Some("stream_open") => {
                                if active.lock().await.len() >= MAX_STREAMS {
                                    continue;
                                }
                                let sid = p.get("session_id").and_then(|v| v.as_str()).unwrap_or("?").to_string();
                                let tip = p.get("target_ip").and_then(|v| v.as_str()).unwrap_or("127.0.0.1").to_string();
                                let tport = p.get("target_port").and_then(|v| v.as_u64()).unwrap_or(443) as u16;
                                let thost = p.get("target_host").and_then(|v| v.as_str()).map(|s| s.to_string());
                                let path_id = p.get("path_id").and_then(|v| v.as_str()).unwrap_or("direct");
                                let dest = thost.unwrap_or_else(|| tip.clone());

                                let (tcp_tx, tcp_rx) = mpsc::unbounded_channel::<Vec<u8>>();
                                active.lock().await.insert(sid.clone(), tcp_tx);

                                if !sid.starts_with("probe_") {
                                    let _ = app_handle.emit(
                                        "seller:stream-open",
                                        StreamEvent {
                                            session_id: sid.clone(),
                                            target_ip: tip.clone(),
                                            target_port: tport,
                                            route_index: None,
                                        },
                                    );
                                }

                                let upstream_opt = path_map.get(path_id).cloned().flatten();
                                let app_cloned = app_handle.clone();
                                let sid_cloned = sid.clone();
                                let active_cloned = active.clone();
                                let tx_cloned = relay_tx.clone();

                                let handle = tokio::spawn(async move {
                                    run_stream_relay(
                                        app_cloned.clone(),
                                        &dest,
                                        &tip,
                                        tport,
                                        upstream_opt.as_ref(),
                                        &tx_cloned,
                                        tcp_rx,
                                        &sid_cloned,
                                    ).await;

                                    active_cloned.lock().await.remove(&sid_cloned);
                                    if !sid_cloned.starts_with("probe_") {
                                        let _ = app_cloned.emit("seller:stream-closed", &sid_cloned);
                                    }
                                });
                                relay_tasks.push(handle);
                            }
                            _ => {}
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        let _ = relay_tx.send(Message::Pong(payload));
                    }
                    Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(Message::Close(_))) | None => {
                        abort_path_tasks(&relay_drain, &relay_tasks);
                        return Ok(());
                    }
                    Some(Err(e)) => {
                        abort_path_tasks(&relay_drain, &relay_tasks);
                        return Err(format!("WS read error: {}", e));
                    }
                    _ => {}
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Tauri commands for seller lifecycle
// ---------------------------------------------------------------------------

#[tauri::command]
pub async fn start_seller(
    app_handle: AppHandle,
    state: State<'_, SellerState>,
    backend_url: String,
    upstreams_json: String,
    include_direct: bool,
) -> Result<(), String> {
    let upstreams: Vec<UpstreamProxy> = serde_json::from_str(&upstreams_json)
        .map_err(|e| format!("Invalid upstreams: {}", e))?;
    validate_seller_paths(&upstreams, include_direct).map_err(|e| e.to_string())?;

    let _ = stop_seller(state.clone()).await;

    let (tx, rx) = tokio::sync::oneshot::channel();

    {
        let mut shutdown = state.shutdown_tx.lock().map_err(|e| e.to_string())?;
        *shutdown = Some(tx);
    }

    let app_handle_clone = app_handle.clone();
    tokio::spawn(async move {
        if let Err(e) =
            run_seller_ws_loop(app_handle_clone, backend_url, upstreams, include_direct, rx).await
        {
            eprintln!("Seller loop error: {}", e);
        }
    });

    Ok(())
}

#[tauri::command]
pub async fn stop_seller(state: State<'_, SellerState>) -> Result<(), String> {
    let mut shutdown = state.shutdown_tx.lock().map_err(|e| e.to_string())?;
    if let Some(tx) = shutdown.take() {
        let _ = tx.send(());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Unit tests for seller functionality
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_base64_encode_decode_roundtrip() {
        // Empty
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_decode(""), Some(vec![]));

        // 1 byte padding (==)
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_decode("Zg=="), Some(b"f".to_vec()));

        // 2 bytes padding (=)
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_decode("Zm8="), Some(b"fo".to_vec()));

        // 3 bytes (no padding)
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_decode("Zm9v"), Some(b"foo".to_vec()));

        // Binary data (all 256 byte values)
        let binary_data: Vec<u8> = (0..=255).collect();
        let encoded = base64_encode(&binary_data);
        let decoded = base64_decode(&encoded);
        assert_eq!(decoded, Some(binary_data));
    }

    #[test]
    fn test_base64_decode_invalid() {
        // Invalid character
        assert_eq!(base64_decode("Zg!="), None);
    }

    #[test]
    fn test_percent_encode() {
        // Alphanumerics & unreserved chars preserved
        assert_eq!(percent_encode("abcXYZ123-._~"), "abcXYZ123-._~");

        // Special characters encoded
        assert_eq!(percent_encode("foo/bar?baz=1&token=a+b"), "foo%2Fbar%3Fbaz%3D1%26token%3Da%2Bb");

        // Space encoded as %20
        assert_eq!(percent_encode("hello world"), "hello%20world");
    }

    #[test]
    fn test_build_paths_direct_only() {
        let upstreams = vec![];
        let paths = build_paths(&upstreams, true);
        assert_eq!(paths.len(), 1);
        assert_eq!(paths[0].0, "direct");
        assert!(paths[0].1.is_none());
    }

    #[test]
    fn test_validate_seller_paths_rejects_empty_without_direct() {
        let upstreams = vec![];
        assert!(validate_seller_paths(&upstreams, false).is_err());
    }

    #[test]
    fn test_build_paths_no_direct_empty_upstreams_returns_no_paths() {
        assert!(build_paths(&[], false).is_empty());
    }

    #[test]
    fn test_build_paths_with_upstreams() {
        let upstreams = vec![
            UpstreamProxy {
                address: "1.1.1.1:1080".to_string(),
                username: "u1".to_string(),
                password: "p1".to_string(),
            },
            UpstreamProxy {
                address: "2.2.2.2:1080".to_string(),
                username: "u2".to_string(),
                password: "p2".to_string(),
            },
        ];

        // With direct included
        let paths_with_direct = build_paths(&upstreams, true);
        assert_eq!(paths_with_direct.len(), 3);
        assert_eq!(paths_with_direct[0].0, "direct");
        assert_eq!(paths_with_direct[1].0, "upstream_0");
        assert_eq!(paths_with_direct[1].1.as_ref().unwrap().address, "1.1.1.1:1080");
        assert_eq!(paths_with_direct[2].0, "upstream_1");

        // Without direct
        let paths_no_direct = build_paths(&upstreams, false);
        assert_eq!(paths_no_direct.len(), 2);
        assert_eq!(paths_no_direct[0].0, "upstream_0");
        assert_eq!(paths_no_direct[1].0, "upstream_1");
    }

    #[test]
    fn test_seller_state_management() {
        let state = SellerState::new();
        assert!(state.shutdown_tx.lock().unwrap().is_none());

        let (tx, _rx) = tokio::sync::oneshot::channel();
        *state.shutdown_tx.lock().unwrap() = Some(tx);
        assert!(state.shutdown_tx.lock().unwrap().is_some());

        let taken = state.shutdown_tx.lock().unwrap().take();
        assert!(taken.is_some());
        assert!(state.shutdown_tx.lock().unwrap().is_none());
    }

    #[test]
    fn test_stream_event_serialization() {
        let event = StreamEvent {
            session_id: "sess_123".to_string(),
            target_ip: "192.168.1.1".to_string(),
            target_port: 8080,
            route_index: Some(2),
        };

        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(json["session_id"], "sess_123");
        assert_eq!(json["target_ip"], "192.168.1.1");
        assert_eq!(json["target_port"], 8080);
        assert_eq!(json["route_index"], 2);
    }
}
