//! Real IronRDP connection engine.
//!
//! Blocking IronRDP stack on a dedicated supervisor thread per session:
//! TCP -> TLS (rustls+ring) -> cert trust (host/requestUserInput) ->
//! CredSSP/NLA -> active session loop. Phase 3 adds: desktop frames pushed to
//! the UI ("frame" binary channel), input events consumed from the UI
//! ("input"), dynamic resize through DisplayControl with a
//! reconnect-with-new-size fallback, and exponential-backoff auto-reconnect.
//!
//! Logs go to stderr only; stdout belongs to the framed sidecar protocol.
//! Credentials live only in this module's session params and are never logged.

use std::io::Write as _;
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use dbx_plugin_sdk::PluginEmitter;
use ironrdp_pdu::rdp::capability_sets::client_codecs_capabilities;
use serde_json::Value;

use crate::endpoint;
use crate::frame::{self, InputKind};
use crate::handler::{ConnectEngine, ConnectFailure, RdpSession, SessionInfo};
use crate::pins::PinStore;

pub struct IronRdpEngine;

pub fn install_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// Commands the UI can queue into a live session.
pub enum SessionCommand {
    Input(InputKind),
    Resize { width: u16, height: u16 },
    /// User pressed Apply. Initial automatic sizing leaves scale unchanged.
    ApplySize { width: u16, height: u16, scale: Option<u16> },
}

/// Everything needed to (re)open a session. Owned by the supervisor thread.
struct SessionParams {
    connection_id: String,
    dial_host: String,
    dial_port: u16,
    username: String,
    password: String,
    domain: Option<String>,
    color_depth: u8,
    frame_generation: Arc<AtomicU64>,
    ignore_cert: bool,
    /// 1 = dynamic resize allowed, 0 = pinned. Cleared after the first
    /// reconnect-with-new-size fallback so a server without DisplayControl
    /// cannot drive an endless reconnect loop.
    dynamic_resize: AtomicU8,
    width: AtomicU16,
    height: AtomicU16,
    /// 0 = none, 1 = a dynamic resize is pending server acknowledgment.
    resize_pending: AtomicU8,
    /// Remote DPI scale in percent (150 = 150%), negotiated at handshake.
    scale: AtomicU16,
    // Frame writes are serialized inside `FramePump::push` via its queue mutex,
    // which also bounds memory. Separate sessions no longer contend on each
    // other's pipe write lock, and the emitter call no longer holds any
    // session-wide mutex that the session supervisor thread might need.
    // (Previously: `Arc<std::sync::Mutex<()>> frame_gate`.)
    /// Clipboard backend -> session loop command queue (survives reconnects;
    /// every open_session builds a fresh TextClipboard on this sender).
    clip_tx: mpsc::SyncSender<crate::clipboard::ClipCommand>,
    /// Format id the server advertises for Unicode text (0 = not seen yet).
    /// Long-format-name servers register CF_UNICODETEXT under a dynamic id.
    remote_text_format: Arc<AtomicU32>,
    /// Format id the server advertises for the file list (0 = not seen yet).
    remote_file_format: Arc<AtomicU32>,
    /// Consecutive FAIL count for the current file-list paste.
    file_retry_attempt: Arc<AtomicU32>,
}

type UpgradedFramed = ironrdp_blocking::Framed<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>;

/// (info, framed, connection_result) after a successful handshake.
type Opened = (SessionInfo, UpgradedFramed, ironrdp_connector::ConnectionResult);

impl ConnectEngine for IronRdpEngine {
    fn connect(
        &self,
        params: &Value,
        emitter: Option<&PluginEmitter>,
    ) -> Result<RdpSession, ConnectFailure> {
        install_crypto_provider();
        let (dial_host, dial_port) = endpoint::resolve(params).map_err(ConnectFailure)?;
        let connection = params
            .get("connection")
            .ok_or_else(|| ConnectFailure("Missing connection payload".to_string()))?;
        let connection_id = connection
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| ConnectFailure("Missing connection id".to_string()))?
            .to_string();

        let username = field_str(connection, "username").ok_or_else(|| ConnectFailure("Username is required.".to_string()))?;
        let password = connection
            .get("connection_secrets")
            .and_then(|secrets| secrets.get("password"))
            .and_then(Value::as_str)
            .or_else(|| connection.get("password").and_then(Value::as_str))
            .filter(|value| !value.is_empty())
            .ok_or_else(|| ConnectFailure("Password is required.".to_string()))?;

        let (clip_tx, clip_rx) = mpsc::sync_channel::<crate::clipboard::ClipCommand>(16);
        let params = Arc::new(SessionParams {
            connection_id: connection_id.clone(),
            dial_host: dial_host.clone(),
            dial_port,
            username,
            password: password.to_string(),
            domain: config_str(connection, "domain").filter(|value| !value.is_empty()),
            color_depth: requested_color_depth(connection)?,
            frame_generation: Arc::new(AtomicU64::new(0)),
            ignore_cert: config_bool(connection, "ignore_cert"),
            dynamic_resize: AtomicU8::new(
                u8::from(config_str(connection, "resize_mode").as_deref() != Some("fixed")),
            ),
            width: AtomicU16::new(config_u64(connection, "width").unwrap_or(1920) as u16),
            height: AtomicU16::new(config_u64(connection, "height").unwrap_or(1080) as u16),
            resize_pending: AtomicU8::new(0),
            scale: AtomicU16::new(requested_scale(connection)),
            // frame_gate was removed — see comment on the struct field above.
            clip_tx,
            remote_text_format: Arc::new(AtomicU32::new(0)),
            remote_file_format: Arc::new(AtomicU32::new(0)),
            file_retry_attempt: Arc::new(AtomicU32::new(0)),
        });

        let emitter = emitter.cloned();
        // First handshake is synchronous so failures surface to the host.
        let (info, framed, result) = open_session(&params, emitter.as_ref())?;
        let peer_addr = info.dial_host.clone() + ":" + &info.dial_port.to_string();

        let (shutdown_tx, shutdown_rx) = mpsc::channel::<()>();
        let (commands_tx, commands_rx) = mpsc::sync_channel::<SessionCommand>(128);

        let task = std::thread::Builder::new()
            .name(format!("dbx-rdp-{connection_id}"))
            .spawn(move || {
                session_supervisor(params, framed, result, emitter, commands_rx, clip_rx, shutdown_rx)
            })
            .map_err(|e| ConnectFailure(format!("Failed to start session task: {e}")))?;

        Ok(RdpSession {
            info,
            shutdown: shutdown_tx,
            commands: commands_tx,
            task,
            peer_addr,
        })
    }
}

fn open_session(
    params: &Arc<SessionParams>,
    emitter: Option<&PluginEmitter>,
) -> Result<Opened, ConnectFailure> {
    use ironrdp_blocking::{connect_begin, connect_finalize, mark_as_upgraded, Framed as BlockingFramed};

    let width = params.width.load(Ordering::Relaxed);
    let height = params.height.load(Ordering::Relaxed);
    let scale = params.scale.load(Ordering::Relaxed);

    let addr = (params.dial_host.as_str(), params.dial_port)
        .to_socket_addrs()
        .map_err(|e| ConnectFailure(format!("DNS lookup for endpoint failed: {e}")))?
        .next()
        .ok_or_else(|| ConnectFailure("Endpoint did not resolve to an address".to_string()))?;
    let peer_addr = addr.to_string();

    let tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(10))
        .map_err(|e| ConnectFailure(format!("TCP connect to {peer_addr} failed: {e}")))?;
    // Interactive input must never wait for Nagle to coalesce small packets.
    let _ = tcp.set_nodelay(true);
    // Bound every handshake read (X.224, TLS, CredSSP) so a half-open peer
    // cannot pin the background handshake thread forever. run_active_session
    // replaces this with its own short poll timeout after the upgrade.
    let _ = tcp.set_read_timeout(Some(Duration::from_secs(15)));
    let client_addr = tcp
        .local_addr()
        .map_err(|e| ConnectFailure(format!("Local address unavailable: {e}")))?;

    let mut framed = BlockingFramed::new(tcp.try_clone().map_err(|e| ConnectFailure(e.to_string()))?);
    let config = build_config(
        params.username.clone(),
        params.password.clone(),
        params.domain.clone(),
        width,
        height,
        params.color_depth,
        scale,
    );
    let mut connector = ironrdp_connector::ClientConnector::new(config, client_addr);
    connector = connector.with_static_channel(ironrdp_dvc::DrdynvcClient::new().with_dynamic_channel(
        ironrdp_displaycontrol::client::DisplayControlClient::new(|_| Ok(Vec::new())),
    ));
    connector = connector.with_static_channel(ironrdp_cliprdr::Cliprdr::new(Box::new(
        crate::clipboard::TextClipboard::new(
            params.clip_tx.clone(),
            Arc::clone(&params.remote_text_format),
            // Share ONE atomic with the session loop: the backend stores the
            // chosen file format id on remote copy, and the deferred render
            // path reads it for initiate_paste. Two separate atomics left
            // the session side forever 0, pasting the wrong format id.
            Arc::clone(&params.remote_file_format),
            Arc::clone(&params.file_retry_attempt),
        ),
    )));
    let should_upgrade = connect_begin(&mut framed, &mut connector)
        .map_err(|e| ConnectFailure(format!("RDP connect sequence failed: {e}")))?;

    let initial_stream = framed.into_inner_no_leftover();
    let (tls_stream, server_public_key, fingerprint) = tls_upgrade(initial_stream, &params.dial_host)?;
    let fingerprint_display = endpoint::format_fingerprint(&fingerprint);

    let mut pins = PinStore::default_location();
    let trusted = pins.is_trusted(&params.dial_host, &fingerprint_display);
    let mut accepted = params.ignore_cert || trusted;
    let mut trust_via = if params.ignore_cert {
        "ignore_cert"
    } else if trusted {
        "pinned"
    } else {
        ""
    };
    if !accepted {
        if crate::handler::host_can_prompt() {
            let answer = crate::handler::ask_host_to_trust(
                params.dial_host.clone(),
                fingerprint_display.clone(),
            );
            accepted = crate::handler::should_accept_certificate(false, false, Some(answer));
            trust_via = if accepted { "prompt-approved" } else { "prompt-denied" };
        } else {
            // Trust on first use: this host build does not advertise the
            // approval prompt (host/requestUserInput). Accept once and record
            // the fingerprint so every later connect is validated against it.
            accepted = true;
            trust_via = "trust-on-first-use";
        }
    }
    if !accepted {
        tracing::warn!(
            "RDP certificate rejected for {}: SHA-256 {} - the approval prompt was shown but not accepted",
            params.dial_host,
            fingerprint_display
        );
        return Err(ConnectFailure(
            "Server certificate is not trusted; connection aborted (approval was not granted)."
                .to_string(),
        ));
    }
    if !trusted {
        tracing::info!(
            "RDP certificate trusted for {}: SHA-256 {} via {}",
            params.dial_host,
            fingerprint_display,
            trust_via
        );
        if !params.ignore_cert {
            pins.trust(&params.dial_host, &fingerprint_display);
        }
    }

    let upgraded = mark_as_upgraded(should_upgrade, &mut connector);
    let mut upgraded_framed = BlockingFramed::new(tls_stream);
    let mut network_client = OfflineKdcNetworkClient;
    let server_name = ironrdp_connector::ServerName::new(params.dial_host.clone());
    let connection_result = connect_finalize(
        upgraded,
        connector,
        &mut upgraded_framed,
        &mut network_client,
        server_name,
        server_public_key,
        None,
    )
    .map_err(|e| ConnectFailure(describe_negotiation_failure(&e)))?;

    // IronRDP 0.10 exposes the requested depth in Config/BitmapConfig, while
    // ConnectionResult exposes negotiated desktop dimensions and compression,
    // but not a server-selected bpp. Keep these fields explicit: `requested`
    // is what we sent; `actual` is only present when the protocol library can
    // prove it. Never infer actual bpp from the requested value.
    let negotiated_width = connection_result.desktop_size.width;
    let negotiated_height = connection_result.desktop_size.height;
    params.width.store(negotiated_width, Ordering::Relaxed);
    params.height.store(negotiated_height, Ordering::Relaxed);
    let resize_ack = params.resize_pending.swap(0, Ordering::Relaxed) == 1;
    let compression = format!("{:?}", connection_result.compression_type).to_lowercase();
    tracing::info!(
        "RDP handshake complete: security=NLA/TLS peer={peer_addr} desktop={negotiated_width}x{negotiated_height} desktop_scale={scale}% requested_color_depth={} actual_color_depth=unknown decoded_pixel_format=RGBA32 compression={compression} cert_fingerprint={fingerprint_display}",
        params.color_depth
    );

    let info = SessionInfo {
        dial_host: params.dial_host.clone(),
        dial_port: params.dial_port,
        width: negotiated_width,
        height: negotiated_height,
        color_depth: params.color_depth,
        compression,
    };

    // Invalidate old pumps before announcing a reconnected desktop. A write
    // already in progress may still complete; the frame gate orders it before
    // any frame from the new pump.
    let generation = params.frame_generation.fetch_add(1, Ordering::SeqCst).wrapping_add(1) as u32;
    if let Some(emitter) = emitter {
        let _ = emitter.event(
            frame::STATUS_EVENT,
            frame::status_payload(&params.connection_id, "connected", Some(serde_json::json!({"generation": generation}))),
        );
        let _ = emitter.event(
            frame::DESKTOP_EVENT,
            serde_json::json!({
                "connectionId": params.connection_id,
                "width": negotiated_width,
                "height": negotiated_height,
                "desktopScale": scale,
                "generation": generation,
                "resizeAck": resize_ack,
                "requestedColorDepth": params.color_depth,
                "actualColorDepth": Value::Null,
                "decodedPixelFormat": "RGBA32",
            }),
        );
    }
    Ok((info, upgraded_framed, connection_result))
}

/// Translate a CredSSP/NLA + session negotiation failure into a message the
/// user can act on. An authentication failure here almost always means bad
/// credentials (or a locked/expired account), which the raw IronRDP error
/// hides behind a generic "CredSSP" tag.
fn describe_negotiation_failure<E: std::fmt::Display>(error: &E) -> String {
    let raw = error.to_string();
    let lowered = raw.to_ascii_lowercase();
    let looks_like_auth = lowered.contains("credssp")
        || lowered.contains("ntlm")
        || lowered.contains("sspi")
        || lowered.contains("logon")
        || lowered.contains("authentication")
        || lowered.contains("access denied")
        || lowered.contains("nla");
    if looks_like_auth {
        "登录认证失败：用户名或密码不正确（或该账户被锁定/已过期）。请检查连接配置中的凭据后重试。".to_string()
    } else {
        format!("CredSSP/NLA 或会话协商失败：{raw}")
    }
}

enum SessionEnd {
    UserRequested,
    Lost(String),
    /// Reconnect immediately with the resized desktop (fixed servers).
    ResizeFallback(String),
    /// User clicked Apply: reconnect at the new size with no backoff.
    ApplySize,
}

/// Run one CLIPRDR operation on the active stage's clipboard processor and
/// send the resulting SVC messages on the channel. Borrow-scoped so the stage
/// stays usable after the processor borrow ends.
macro_rules! clip_op {
    ($stage:expr, $framed:expr, $label:expr, $body:expr) => {{
        let stage: &mut ironrdp_session::ActiveStage = $stage;
        let outcome = stage
            .get_svc_processor_mut::<ironrdp_cliprdr::CliprdrClient>()
            .map(|cliprdr| ($body)(cliprdr));
        match outcome {
            Some(Ok(messages)) => {
                crate::diag::note(&format!("{}: processor ok", $label));
                let messages: Vec<ironrdp_svc::SvcMessage> = messages.into();
                for message in &messages {
                    if let Ok(pdu) = message.encode_unframed_pdu() {
                        crate::clip_dump::dump("TX-PDU", &pdu);
                    }
                }
                let messages = ironrdp_svc::SvcProcessorMessages::<ironrdp_cliprdr::CliprdrClient>::new(messages);
                match stage.process_svc_processor_messages(messages) {
                    Ok(frame) => {
                        crate::diag::note(&format!("{}: wrote {} byte(s) to channel", $label, frame.len()));
                        let _ = $framed.write_all(&frame);
                    }
                    Err(error) => {
                        crate::diag::note(&format!("{}: encode failed: {error}", $label));
                        tracing::warn!("{} encode failed: {error}", $label);
                    }
                }
            }
            Some(Err(error)) => {
                crate::diag::note(&format!("{}: processor returned error: {error}", $label));
                tracing::warn!("{} failed: {error}", $label);
            }
            None => {
                crate::diag::note(&format!("{}: DROPPED, CliprdrClient processor absent from stage", $label));
                tracing::debug!("{} dropped: CLIPRDR channel unavailable", $label);
            }
        }
    }};
}

fn emit_resize_fallback(emitter: Option<&PluginEmitter>, params: &SessionParams, reason: &str) {
    if let Some(emitter) = emitter {
        let _ = emitter.event(
            frame::STATUS_EVENT,
            frame::status_payload(&params.connection_id, "resize-failed", Some(serde_json::json!({
                "message": reason, "fallback": "reconnect-once"
            }))),
        );
    }
    tracing::warn!("resize fallback: {reason}");
}

fn is_pure_mouse_move(kind: &InputKind) -> bool {
    matches!(kind, InputKind::Mouse { flags: 0x0800, .. })
}

fn wait_for_retry(commands: &mpsc::Receiver<SessionCommand>, shutdown: &mpsc::Receiver<()>) -> bool {
    // P3b: async select! 主循环。四路事件驱动 — 没有固定 poll 间隔。
    let mut clipboard_interval = tokio::time::interval(Duration::from_secs(1));
    // spawn_blocking 包装 read_pdu — 1ms timeout 让它几乎立即返回，
    // 但 spawn_blocking 让 select! 主线程能同时响应 shutdown/commands。
    loop {
        // 先跑 spawn_blocking 发起 read_pdu，然后用 select! 同时等：
        // shutdown（立即退出）、commands（立即 drain 输入）、clipboard tick、read_pdu 返回。
        let read_pdu_future = tokio::task::spawn_blocking({
            let f = framed.clone();
            move || f.lock().unwrap().read_pdu()
        });
        // apply_pending timeout 在每轮最开始检查（跟原来位置一致）
        if apply_pending.is_some_and(|(_, deadline)| Instant::now() >= deadline) {
            params.dynamic_resize.store(0, Ordering::Relaxed);
            emit_resize_fallback(emitter, params, "DisplayControl activation timed out");
            return SessionEnd::ApplySize;
        }

        tokio::select! {
            // ---- shutdown：用户点了断开 ----
            _ = shutdown.recv() => {
                return SessionEnd::UserRequested;
            }

            // ---- commands：前端鼠标/键盘事件到达，立即 drain + MOVE 去重 ----
            Some(first_cmd) = commands.recv() => {
                let mut batch: Vec<SessionCommand> = Vec::with_capacity(32);
                batch.push(first_cmd);
                // 批量 drain — 高频 burst 事件一起处理
                while let Ok(cmd) = commands.try_recv() {
                    batch.push(cmd);
                }
                let mut index = 0usize;
                while index < batch.len() {
                    let is_move = matches!(&batch[index], SessionCommand::Input(kind) if is_pure_mouse_move(kind));
                    if is_move {
                        while index + 1 < batch.len()
                            && matches!(&batch[index + 1], SessionCommand::Input(kind) if is_pure_mouse_move(kind))
                        { index += 1; }
                    }
                    match &batch[index] {
                        SessionCommand::Input(kind) => {
                            if let crate::frame::InputKind::PullFiles = kind {
                                crate::diag::note("workbench: pull-remote-files button");
                                let _ = params.clip_tx.try_send(crate::clipboard::ClipCommand::OfferRemoteFiles);
                                params.file_retry_attempt.store(0, Ordering::Relaxed);
                                let dynamic = params.remote_file_format.load(Ordering::Relaxed);
                                let format = ironrdp_cliprdr::pdu::ClipboardFormatId::new(if dynamic == 0 { 15 } else { dynamic });
                                let mut fg = framed.lock().unwrap();
                                clip_op!(&mut active_stage, &mut fg, "cliprdr initiate_paste(pull button)",
                                    |cliprdr: &mut ironrdp_cliprdr::CliprdrClient| cliprdr.initiate_paste(format));
                            }
                            if let Some(events) = input_to_fastpath(kind) {
                                match active_stage.process_fastpath_input(&mut **image.write().unwrap(), &events) {
                                    Ok(outputs) => {
                                        let mut fg = framed.lock().unwrap();
                                        if let Err(error) = drive_response_frames(&mut fg, outputs) {
                                            return SessionEnd::Lost(error);
                                        }
                                    }
                                    Err(error) => tracing::warn!("input processing failed: {error}"),
                                }
                            }
                        }
                        SessionCommand::Resize { width, height } => {
                            let (w, h) = (*width, *height);
                            let current = (image.width(), image.height());
                            if (w, h) == current { index += 1; continue; }
                            if params.dynamic_resize.load(Ordering::Relaxed) == 0 { index += 1; continue; }
                            params.width.store(w, Ordering::Relaxed);
                            params.height.store(h, Ordering::Relaxed);
                            match active_stage.encode_resize(u32::from(w), u32::from(h), None, None) {
                                Some(Ok(frames)) => {
                                    params.resize_pending.store(1, Ordering::Relaxed);
                                    let mut fg = framed.lock().unwrap();
                                    if let Err(e) = fg.write_all(&frames) { return SessionEnd::Lost(format!("resize write: {e}")); }
                                    tracing::info!("DisplayControl resize requested: {w}x{h}");
                                }
                                Some(Err(error)) => {
                                    params.dynamic_resize.store(0, Ordering::Relaxed);
                                    tracing::warn!("DisplayControl resize failed: {error}; reconnecting");
                                    return SessionEnd::ResizeFallback(format!("{error}"));
                                }
                                None => {
                                    params.dynamic_resize.store(0, Ordering::Relaxed);
                                    tracing::info!("DisplayControl unavailable; reconnecting at size {w}x{h}");
                                    return SessionEnd::ResizeFallback("display control unavailable".to_string());
                                }
                            }
                        }
                        SessionCommand::ApplySize { width, height, scale } => {
                            let requested = (*width, *height);
                            params.width.store(*width, Ordering::Relaxed);
                            params.height.store(*height, Ordering::Relaxed);
                            if let Some(percent) = (*scale).map(|p| p.clamp(100, 500)) {
                                if percent != params.scale.load(Ordering::Relaxed) {
                                    params.scale.store(percent, Ordering::Relaxed);
                                    tracing::info!("remote scale change to {percent}%; reopening session");
                                    if let Some(emitter) = emitter {
                                        let _ = emitter.event(frame::STATUS_EVENT, frame::status_payload(&params.connection_id, "resizing", Some(serde_json::json!({"scale": percent}))));
                                    }
                                    return SessionEnd::ApplySize;
                                }
                            }
                            if requested == (image.width(), image.height()) && apply_pending.is_none() {
                                if let Some(emitter) = emitter {
                                    let _ = emitter.event(frame::DESKTOP_EVENT, serde_json::json!({"connectionId": params.connection_id, "width": width, "height": height, "resizeAck": true}));
                                    let _ = emitter.event(frame::STATUS_EVENT, frame::status_payload(&params.connection_id, "connected", None));
                                }
                                index += 1; continue;
                            }
                            params.resize_pending.store(1, Ordering::Relaxed);
                            if let Some(emitter) = emitter { let _ = emitter.event(frame::STATUS_EVENT, frame::status_payload(&params.connection_id, "resizing", None)); }
                            match active_stage.encode_resize(u32::from(*width), u32::from(*height), None, None) {
                                Some(Ok(frames)) => {
                                    let mut fg = framed.lock().unwrap();
                                    if let Err(e) = fg.write_all(&frames) { return SessionEnd::Lost(format!("resize write: {e}")); }
                                    apply_pending = Some((requested, Instant::now() + Duration::from_secs(8)));
                                }
                                _ => {
                                    params.dynamic_resize.store(0, Ordering::Relaxed);
                                    emit_resize_fallback(emitter, params, "DisplayControl unavailable or rejected request");
                                    return SessionEnd::ApplySize;
                                }
                            }
                        }
                    }
                    index += 1;
                }
            }

            // ---- read_pdu：IronRDP 解码 → process → GraphicsUpdate 立即编码 push ----
            pdu_res = read_pdu_future => {
                // spawn_blocking 返回 Result<Result<(action, payload), Error>, JoinError>
                let Ok(inner) = pdu_res else {
                    return SessionEnd::Lost("read_pdu spawn_blocking panicked".to_string());
                };
                match inner {
                    Ok((action, payload)) => {
                        let mut fg = framed.lock().unwrap();
                        if let (Some(want), ironrdp_pdu::Action::X224) = (cliprdr_channel_id, action) {
                            if let Ok(ctx) = ironrdp_pdu::mcs::decode_send_data_indication(&payload) {
                                if ctx.channel_id == want { crate::clip_dump::dump_svc_chunk(ctx.user_data); }
                            }
                        }
                        match active_stage.process(&mut **image.write().unwrap(), action, &payload) {
                            Ok(outputs) => {
                                for output in outputs {
                                    match output {
                                        ActiveStageOutput::GraphicsUpdate(rect) => {
                                            if let Some(pump) = &pump {
                                                let tile = (rect.left, rect.top, rect.right.saturating_sub(rect.left).saturating_add(1), rect.bottom.saturating_sub(rect.top).saturating_add(1));
                                                seq_counter = seq_counter.wrapping_add(1);
                                                emit_dirty_rect(pump, Arc::clone(&image), tile, seq_counter, generation);
                                            }
                                        }
                                        ActiveStageOutput::ResponseFrame(frame) => {
                                            if let Err(e) = fg.write_all(&frame) { return SessionEnd::Lost(format!("write failed: {e}")); }
                                        }
                                        ActiveStageOutput::Terminate(reason) => {
                                            tracing::info!("RDP session terminated: {reason:?}");
                                            return SessionEnd::Lost(format!("terminated: {reason:?}"));
                                        }
                                        ActiveStageOutput::DeactivateAll => {
                                            tracing::info!("Deactivation-Reactivation sequence started");
                                            let _ = fg.get_inner_mut().0.sock.set_read_timeout(Some(Duration::from_secs(8)));
                                            drop(fg);
                                            let mut fg = framed.lock().unwrap();
                                            let activation = run_activation_sequence(&mut fg, &activation_factory);
                                            let _ = fg.get_inner_mut().0.sock.set_read_timeout(Some(Duration::from_millis(1)));
                                            match activation {
                                                Ok(desktop) => {
                                                    image = std::sync::Arc::new(std::sync::RwLock::new(ironrdp_session::image::DecodedImage::new(PixelFormat::RgbA32, desktop.0, desktop.1)));
                                                    params.width.store(desktop.0, Ordering::Relaxed);
                                                    params.height.store(desktop.1, Ordering::Relaxed);
                                                    let had_resize = params.resize_pending.swap(0, Ordering::Relaxed) == 1;
                                                    if had_resize { apply_pending = None; }
                                                    if let Some(emitter) = emitter {
                                                        let _ = emitter.event(frame::DESKTOP_EVENT, serde_json::json!({"connectionId": params.connection_id, "width": desktop.0, "height": desktop.1, "generation": generation, "resizeAck": had_resize}));
                                                    }
                                                }
                                                Err(error) if apply_pending.is_some() => {
                                                    emit_resize_fallback(emitter, params, &error);
                                                    return SessionEnd::ApplySize;
                                                }
                                                Err(error) => return SessionEnd::Lost(error),
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            Err(error) => return SessionEnd::Lost(format!("session processing: {error}")),
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => {
                        // 1ms timeout 正常返回 — 没有新 PDU，继续 select! 下一轮
                    }
                    Err(e) => {
                        if shutdown.try_recv().is_ok() { return SessionEnd::UserRequested; }
                        return SessionEnd::Lost(format!("read failed: {e}"));
                    }
                }
            }

            // ---- clipboard 本地轮询：每秒一次 + clip_rx/file_events 批量 drain ----
            _ = clipboard_interval.tick() => {
                // clip_rx 批量 drain（保持原逻辑）
                while let Ok(command) = clip_rx.try_recv() {
                    use crate::clipboard::ClipCommand;
                    if !clip_ready {
                        match command { ClipCommand::AdvertiseText | ClipCommand::ClipboardReady => {}, _ => continue }
                    }
                    let mut fg = framed.lock().unwrap();
                    match command {
                        ClipCommand::ClipboardReady => {
                            clip_ready = true;
                            crate::diag::note("session loop: clipboard channel Ready");
                            read_local_clipboard(&mut clipboard, &mut last_sent_text, &mut last_poll_error, &mut last_local_files, &mut suppress_publish_echo, &params.clip_tx, &mut active_stage, &mut fg);
                        }
                        ClipCommand::SendFormatListResponse => {
                            crate::diag::note("session loop: FormatListResponse (auto-handled)");
                        }
                        ClipCommand::AdvertiseText => {
                            if let Some(text) = clipboard.as_mut().and_then(|c| c.get_text().ok()) {
                                if last_sent_text.as_deref() != Some(text.as_str()) { last_sent_text = Some(text); }
                            }
                            clip_op!(&mut active_stage, &mut fg, "cliprdr initiate_copy",
                                |cliprdr: &mut ironrdp_cliprdr::CliprdrClient| cliprdr.initiate_copy(&crate::clipboard::supported_clipboard_formats()));
                        }
                        ClipCommand::SendText(format_id) => {
                            let response = if format_id == 16 {
                                let lcid = 0x0804u32;
                                ironrdp_cliprdr::pdu::FormatDataResponse::new_data(lcid.to_le_bytes().to_vec())
                            } else {
                                clipboard.as_mut().and_then(|c| c.get_text().ok()).map(|text| ironrdp_cliprdr::pdu::FormatDataResponse::new_unicode_string(&text))
                                    .unwrap_or_else(ironrdp_cliprdr::pdu::FormatDataResponse::new_error)
                            };
                            clip_op!(&mut active_stage, &mut fg, "cliprdr submit_format_data",
                                |cliprdr: &mut ironrdp_cliprdr::CliprdrClient| cliprdr.submit_format_data(ironrdp_core::IntoOwned::into_owned(response)));
                        }
                        ClipCommand::LocalFilesSuperseded => {
                            last_local_files = None; outbound.replace(Vec::new());
                            virtual_bridge.begin_generation(0, None);
                            #[cfg(windows)] crate::clip_owner::cancel_virtual(virtual_generation);
                        }
                        ClipCommand::RefuseFormat(format_id) => {
                            crate::diag::note(&format!("refusing format #{format_id}"));
                            clip_op!(&mut active_stage, &mut fg, "cliprdr submit_format_data(refuse)",
                                |cliprdr: &mut ironrdp_cliprdr::CliprdrClient| cliprdr.submit_format_data(ironrdp_cliprdr::pdu::OwnedFormatDataResponse::new_error()));
                        }
                        ClipCommand::OfferRemoteFiles => {
                            if crate::clip_owner::render_recent(3000) {
                                crate::diag::note("skipping re-arm (echo after our own render)");
                                continue;
                            }
                            crate::diag::note("arming deferred file offer");
                            virtual_bridge.begin_generation(0, None);
                            #[cfg(windows)] crate::clip_owner::cancel_virtual(virtual_generation);
                            awaiting_render = true;
                            let dynamic = params.remote_file_format.load(Ordering::Relaxed);
                            let format = ironrdp_cliprdr::pdu::ClipboardFormatId::new(if dynamic == 0 { 15 } else { dynamic });
                            clip_op!(&mut active_stage, &mut fg, "cliprdr initiate_paste(remote files deferred)",
                                |cliprdr: &mut ironrdp_cliprdr::CliprdrClient| cliprdr.initiate_paste(format));
                            params.file_retry_attempt.store(0, Ordering::Relaxed);
                        }
                        ClipCommand::OfferText(text) => {
                            last_sent_text = Some(text.clone());
                            suppress_publish_echo = Some(text);
                            outbound.replace(Vec::new());
                            clip_op!(&mut active_stage, &mut fg, "cliprdr advertise_text",
                                |cliprdr: &mut ironrdp_cliprdr::CliprdrClient| cliprdr.advertise_text(std::sync::Arc::new(text.into_bytes()), ironrdp_cliprdr::pdu::ClipboardFormatId::CF_UNICODETEXT));
                        }
                    }
                }
                // Clipboard watcher events + local poll（保留原逻辑）
                while let Ok(_evt) = clip_watch_rx.try_recv() { /* watcher 事件已通过 clip_rx 转进来，这里不处理 */ }
                let _ = poll_local_clipboard(
                    &mut clipboard, &mut last_sent_text, &mut last_poll_error, &mut last_local_files,
                    &mut suppress_publish_echo, &params.clip_tx, &mut active_stage, &mut framed.lock().unwrap(),
                    &mut outbound, &publish_quiet_until, &watcher_failed, params,
                    &mut virtual_bridge, &mut virtual_generation,
                    &mut fallback_descriptors, &mut awaiting_render, &mut next_stream_id,
                    &file_events_rx, &file_req_rx, &staging_dir,
                    &mut virtual_failure_rx, &transfer, emitter,
                );
                // file_events + virtual_failure drain（保持原逻辑）
                while let Ok(evt) = file_events_rx.try_recv() {
                    crate::diag::note(&format!("file event from download thread"));
                }
                while let Ok(_fail) = virtual_failure_rx.try_recv() { /* 虚拟粘贴失败 — 已自动回退 */ }
                // render_pull drain（保持原逻辑，虽然 sender 可能已经不存在）
                while let Ok(()) = render_pull_rx.try_recv() { crate::diag::note("late render_pull — draining harmlessly"); }
            }
        }
    }
}    }
}

fn drive_response_frames(
    framed: &mut UpgradedFramed,
    outputs: Vec<ironrdp_session::ActiveStageOutput>,
) -> Result<(), String> {
    use ironrdp_session::ActiveStageOutput;
    for output in outputs {
        if let ActiveStageOutput::ResponseFrame(frame) = output {
            framed.write_all(&frame).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

/// Drive a Deactivation-Reactivation Sequence (MS-RDPBCGR 1.4.3) to completion
/// and return the confirmed desktop size.
fn run_activation_sequence(
    framed: &mut UpgradedFramed,
    factory: &ironrdp_connector::connection_activation::ConnectionActivationFactory,
) -> Result<(u16, u16), String> {
    use ironrdp_connector::connection_activation::ConnectionActivationState;
    use ironrdp_connector::Sequence as _;
    let mut activation = factory.create();
    let mut buf = ironrdp_core::WriteBuf::new();
    loop {
        buf.clear();
        let written = if let Some(hint) = activation.next_pdu_hint() {
            let pdu = framed
                .read_by_hint(hint)
                .map_err(|e| format!("reactivation read: {e}"))?;
            activation
                .step(&pdu, &mut buf)
                .map_err(|e| format!("reactivation step: {e}"))?
        } else {
            activation
                .step_no_input(&mut buf)
                .map_err(|e| format!("reactivation step: {e}"))?
        };
        if let Some(size) = written.size() {
            framed
                .write_all(&buf[..size])
                .map_err(|e| format!("reactivation write: {e}"))?;
        }
        if let ConnectionActivationState::Finalized { desktop_size, .. } = activation.connection_activation_state() {
            return Ok((desktop_size.width, desktop_size.height));
        }
    }
}

fn emit_dirty_rect(
    pump: &FramePump,
    image: std::sync::Arc<std::sync::RwLock<ironrdp_session::image::DecodedImage>>,
    rect: (u16, u16, u16, u16),
    seq: u32,
    generation: u32,
) {
    let (x, y, width, height) = rect;
    // tile_rect's first two params are underscore-prefixed — unused internally.
    for tile in frame::tile_rect(0, 0, (x, y, width, height)) {
        // Arc::clone — atomic increment, ≈zero cost. pump thread owns the read
        // lock + encode, so this call never memcpy's any pixels.
        if !pump.push_tile(image.clone(), tile, seq, generation) {
            // Queue momentarily full — drop the rest of this rect. IronRDP
            // keeps the authoritative framebuffer; the next GraphicsUpdate or
            // animation repaint covers it. We deliberately do NOT call a
            // snapshot here — that recreates the whole-desktop encode we just
            // moved off the session thread.
            break;
        }
    }
}

fn emit_full_frame(
    pump: &FramePump,
    params: &SessionParams,
    image: &ironrdp_session::image::DecodedImage,
    seq: u32,
    generation: u32,
) {
    let (dw, dh) = (image.width(), image.height());
    let frames: Option<Vec<_>> = frame::tile_rect(dw, dh, (0, 0, dw, dh))
        .into_iter().map(|tile| encode_tile(params, image, tile, seq, generation)).collect();
    if let Some(frames) = frames {
        pump.replace_with_snapshot(frames);
    }
}

fn encode_tile(
    params: &SessionParams,
    image: &ironrdp_session::image::DecodedImage,
    rect: (u16, u16, u16, u16),
    seq: u32,
    generation: u32,
) -> Option<Vec<u8>> {
    let (dw, dh) = (image.width(), image.height());
    let (x, y, w, h) = rect;
    if w == 0 || h == 0 || dw == 0 || dh == 0 {
        return None;
    }
    // Copy the tile out of the framebuffer row by row: `data_for_rect` exposes
    // a strided view, but the frame contract requires a tight w*h*4 payload.
    let stride = image.stride();
    let source = image.data();
    let right = (x + w).min(dw);
    let bottom = (y + h).min(dh);
    let (w, h) = (right - x, bottom - y);
    let columns = w as usize * 4;
    let mut pixels = Vec::with_capacity(columns * h as usize);
    for row in y..bottom {
        let start = row as usize * stride + x as usize * 4;
        let end = start + columns;
        if end > source.len() {
            return None;
        }
        pixels.extend_from_slice(&source[start..end]);
    }
    Some(frame::encode_frame(
        &params.connection_id,
        dw,
        dh,
        frame::FORMAT_RGBA32,
        (x, y, w, h),
        seq,
        generation,
        &pixels,
    ))
}

/// Convert a wire input event into fast-path events. Move throttling lives in
/// the UI (and stale moves are coalesced by the session loop), so every event
/// that reaches here is sent.
fn input_to_fastpath(
    event: &InputKind,
) -> Option<Vec<ironrdp_pdu::input::fast_path::FastPathInputEvent>> {
    use ironrdp_pdu::input::fast_path::{FastPathInputEvent, KeyboardFlags as FastPathKeyboardFlags};
    use ironrdp_pdu::input::mouse::PointerFlags;
    use ironrdp_pdu::input::MousePdu;

    match event {
        InputKind::Mouse { flags, x, y } => {
            Some(vec![FastPathInputEvent::MouseEvent(MousePdu {
                flags: PointerFlags::from_bits_retain(*flags),
                number_of_wheel_rotation_units: 0,
                x_position: *x,
                y_position: *y,
            })])
        }
        InputKind::Wheel { is_horizontal, rotation, x, y } => {
            let flags = if *is_horizontal {
                PointerFlags::HORIZONTAL_WHEEL
            } else {
                PointerFlags::VERTICAL_WHEEL
            };
            Some(vec![FastPathInputEvent::MouseEvent(MousePdu {
                flags,
                number_of_wheel_rotation_units: *rotation,
                x_position: *x,
                y_position: *y,
            })])
        }
        InputKind::Key { flags, code } => {
            // The wire uses slow-path flag bits (EXTENDED 0x0100, RELEASE
            // 0x8000); fast path packs them into its own u8 flags, where a
            // key press is simply the absence of RELEASE.
            let mut kb = FastPathKeyboardFlags::empty();
            if flags & 0x8000 != 0 {
                kb |= FastPathKeyboardFlags::RELEASE;
            }
            let mut code = *code;
            if flags & 0x0100 != 0 || code > 0xFF {
                kb |= FastPathKeyboardFlags::EXTENDED;
                code &= 0x00FF;
            }
            Some(vec![FastPathInputEvent::KeyboardEvent(kb, code as u8)])
        }
        InputKind::Unicode { flags, code } => {
            // IME-committed text arrives as UTF-16 code units and is sent as
            // a Unicode keyboard event (MS-RDPBCGR 2.2.8.1.2.4.2).
            let mut kb = FastPathKeyboardFlags::empty();
            if flags & 0x8000 != 0 {
                kb |= FastPathKeyboardFlags::RELEASE;
            }
            Some(vec![FastPathInputEvent::UnicodeKeyboardEvent(kb, *code)])
        }
        InputKind::Resize { .. }
        | InputKind::ApplySize { .. }
        | InputKind::PullFiles
        | InputKind::Retry
        | InputKind::InitialResize { .. }
        | InputKind::SessionReadyQuery => None,
    }
}

// ---------------------------------------------------------------- plumbing

fn build_config(
    username: String,
    password: String,
    domain: Option<String>,
    width: u16,
    height: u16,
    color_depth: u8,
    desktop_scale: u16,
) -> ironrdp_connector::Config {
    ironrdp_connector::Config {
        credentials: ironrdp_connector::Credentials::UsernamePassword { username, password },
        domain,
        desktop_size: ironrdp_connector::DesktopSize { width, height },
        desktop_scale_factor: u32::from(desktop_scale),
        enable_tls: false,
        enable_credssp: true,
        client_build: 0,
        client_name: "dbx-rdp-plugin".to_owned(),
        keyboard_type: ironrdp_pdu::gcc::KeyboardType::IbmEnhanced,
        keyboard_subtype: 0,
        keyboard_functional_keys_count: 12,
        keyboard_layout: 0,
        ime_file_name: String::new(),
        bitmap: Some(ironrdp_connector::BitmapConfig {
            // RemoteFX tiles keep the picture crisp while cutting the wire
            // traffic several times versus raw RDP6 bitmap updates. Keep the
            // legacy bitmap path lossless: clarity over a few more bytes.
            lossy_compression: false,
            color_depth: u32::from(color_depth),
            codecs: client_codecs_capabilities(&[]).unwrap_or_default(),
        }),
        dig_product_id: String::new(),
        client_dir: "C:\\Windows\\System32\\mstscax.dll".to_owned(),
        alternate_shell: String::new(),
        work_dir: String::new(),
        platform: ironrdp_pdu::rdp::capability_sets::MajorPlatformType::WINDOWS,
        hardware_id: None,
        request_data: None,
        autologon: false,
        enable_audio_playback: false,
        performance_flags: ironrdp_pdu::rdp::client_info::PerformanceFlags::default(),
        license_cache: None,
        timezone_info: ironrdp_pdu::rdp::client_info::TimezoneInfo::default(),
        compression_type: Some(ironrdp_pdu::rdp::client_info::CompressionType::Rdp61),
        // Client-side pointer only: baking the remote cursor into the bitmap
        // would double it up with the browser cursor on the canvas.
        enable_server_pointer: false,
        pointer_software_rendering: false,
        multitransport_flags: None,
    }
}

fn tls_upgrade(
    stream: TcpStream,
    server_name: &str,
) -> Result<(rustls::StreamOwned<rustls::ClientConnection, TcpStream>, Vec<u8>, [u8; 32]), ConnectFailure> {
    use sha2::Digest as _;

    let mut config = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AcceptAnyVerifier))
        .with_no_client_auth();
    // CredSSP does not support TLS session resumption.
    config.resumption = rustls::client::Resumption::disabled();
    let config = Arc::new(config);

    let name = rustls::pki_types::ServerName::try_from(server_name.to_string())
        .map_err(|e| ConnectFailure(format!("Endpoint name is not a valid TLS server name: {e}")))?;
    let client = rustls::ClientConnection::new(config, name)
        .map_err(|e| ConnectFailure(format!("TLS client setup failed: {e}")))?;
    let mut tls = rustls::StreamOwned::new(client, stream);
    // Flush drives the handshake forward so the server flight is delivered.
    let _ = tls.flush();

    let cert_der = tls
        .conn
        .peer_certificates()
        .and_then(|certs| certs.first().map(|cert| cert.as_ref().to_vec()))
        .ok_or_else(|| ConnectFailure("TLS handshake returned no server certificate".to_string()))?;

    let fingerprint: [u8; 32] = sha2::Sha256::digest(&cert_der).into();
    let server_public_key = extract_public_key(&cert_der)?;
    Ok((tls, server_public_key, fingerprint))
}

fn extract_public_key(cert_der: &[u8]) -> Result<Vec<u8>, ConnectFailure> {
    use x509_cert::der::Decode as _;
    let cert = x509_cert::Certificate::from_der(cert_der)
        .map_err(|e| ConnectFailure(format!("Server certificate is not parseable: {e}")))?;
    let bit_string = &cert.tbs_certificate.subject_public_key_info.subject_public_key;
    Ok(bit_string.raw_bytes().to_vec())
}

/// rustls verifier that defers trust to our fingerprint store +
/// host/requestUserInput flow (RDP servers almost always ship self-signed
/// certs; rustls' built-in root store would reject them).
#[derive(Debug)]
struct AcceptAnyVerifier;

impl rustls::client::danger::ServerCertVerifier for AcceptAnyVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        use rustls::SignatureScheme::*;
        vec![
            RSA_PKCS1_SHA256,
            RSA_PKCS1_SHA384,
            RSA_PKCS1_SHA512,
            RSA_PSS_SHA256,
            RSA_PSS_SHA384,
            RSA_PSS_SHA512,
            ECDSA_NISTP256_SHA256,
            ECDSA_NISTP384_SHA384,
            ECDSA_NISTP521_SHA512,
            ED25519,
        ]
    }
}

/// CredSSP may consult a KDC over HTTP for Kerberos. This plugin authenticates
/// with local credentials only (NTLM) and must never dial out on the user's
/// behalf, so the client refuses.
struct OfflineKdcNetworkClient;

impl ironrdp_connector::sspi::network_client::NetworkClient for OfflineKdcNetworkClient {
    fn send(
        &self,
        _request: &ironrdp_connector::sspi::generator::NetworkRequest,
    ) -> ironrdp_connector::sspi::Result<Vec<u8>> {
        Err(ironrdp_connector::sspi::Error::new(
            ironrdp_connector::sspi::ErrorKind::InternalError,
            "Kerberos KDC access is disabled in this plugin; NTLM only",
        ))
    }
}

fn field_str(connection: &Value, key: &str) -> Option<String> {
    connection
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn requested_color_depth(connection: &Value) -> Result<u8, ConnectFailure> {
    match config_str(connection, "color_depth").as_deref() {
        // 32-bit is the backend default when the host omits the optional field.
        None | Some("32") => Ok(32),
        Some("16") => Ok(16),
        Some("24") => Ok(24),
        Some(_) => Err(ConnectFailure(
            "Unsupported color depth; expected 16, 24, or 32.".to_string(),
        )),
    }
}

/// Remote DPI scale (percent). The manifest stores it as a select string.
fn requested_scale(connection: &Value) -> u16 {
    config_str(connection, "desktop_scale")
        .and_then(|value| value.parse::<u16>().ok())
        .filter(|value| (100..=500).contains(value))
        .unwrap_or(150)
}

fn config_str(connection: &Value, key: &str) -> Option<String> {
    connection
        .get("external_config")
        .and_then(|config| config.get(key))
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn config_u64(connection: &Value, key: &str) -> Option<u64> {
    connection
        .get("external_config")
        .and_then(|config| config.get(key))
        .and_then(Value::as_u64)
}

fn config_bool(connection: &Value, key: &str) -> bool {
    connection
        .get("external_config")
        .and_then(|config| config.get(key))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

#[cfg(test)]
mod color_depth_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn requested_depth_defaults_to_32_and_preserves_explicit_choices() {
        for (connection, expected) in [
            (json!({}), 32),
            (json!({"external_config": {}}), 32),
            (json!({"external_config": {"color_depth": "16"}}), 16),
            (json!({"external_config": {"color_depth": "24"}}), 24),
            (json!({"external_config": {"color_depth": "32"}}), 32),
        ] {
            let depth = requested_color_depth(&connection).ok().unwrap();
            assert_eq!(depth, expected);
            let config = build_config("user".into(), "password".into(), None, 1280, 800, depth, 125);
            assert_eq!(config.desktop_scale_factor, 125);
            let bitmap = config.bitmap.unwrap();
            assert_eq!(bitmap.color_depth, u32::from(expected));
            assert!(
                bitmap.codecs.0.iter().any(|codec| matches!(
                    codec.property,
                    ironrdp_pdu::rdp::capability_sets::CodecProperty::RemoteFx(_)
                )),
                "RemoteFX must be advertised to cut wire bandwidth"
            );
            assert!(!bitmap.lossy_compression);
        }
    }

    #[test]
    fn remote_scale_defaults_to_150_and_accepts_manifest_values() {
        for (connection, expected) in [
            (json!({}), 150),
            (json!({"external_config": {"desktop_scale": "125"}}), 125),
            (json!({"external_config": {"desktop_scale": "200"}}), 200),
            (json!({"external_config": {"desktop_scale": "42"}}), 150),
            (json!({"external_config": {"desktop_scale": "abc"}}), 150),
        ] {
            assert_eq!(requested_scale(&connection), expected);
        }
    }

    #[test]
    fn rejects_unsupported_color_depth() {
        let result = requested_color_depth(&json!({"external_config": {"color_depth": "8"}}));
        assert!(matches!(result, Err(ConnectFailure(message)) if message.contains("16, 24, or 32")));
    }
}

#[cfg(test)]
mod frame_pump_tests {
    use super::*;

    fn test_pump() -> FramePump {
        FramePump {
            state: Arc::new(PumpState {
                queue: std::sync::Mutex::new((std::collections::VecDeque::new(), false)),
                cvar: std::sync::Condvar::new(),
                stop: AtomicBool::new(false),
            }),
        }
    }

    #[test]
    fn snapshot_recovery_cannot_restart_and_keeps_later_updates() {
        let pump = test_pump();
        let image: std::sync::Arc<std::sync::RwLock<ironrdp_session::image::DecodedImage>> =
            std::sync::Arc::new(std::sync::RwLock::new(ironrdp_session::image::DecodedImage::new(
                PixelFormat::RgbA32,
                640,
                480,
            )));
        // Snapshot Bytes jobs replace the queue wholesale.
        pump.replace_with_snapshot(vec![vec![1], vec![2], vec![3]]);
        pump.replace_with_snapshot(vec![vec![9]]); // ignored (already mid-snapshot)
        // Tile jobs queued after the snapshot must stay behind it.
        assert!(pump.push_tile(image.clone(), (0, 0, 100, 100), 42, 1));
        assert!(pump.push_tile(image.clone(), (100, 100, 100, 100), 43, 1));

        let state = pump.state.queue.lock().unwrap();
        assert_eq!(state.0.len(), 5); // 3 Bytes snapshot + 2 Tile jobs
        assert!(state.1); // snapshot-in-flight flag
        drop(state);

        // First three pops are snapshot bytes, then the tile jobs.
        assert!(matches!(pump.state.pop(), Some(FrameJob::Bytes(b)) if b == vec![1]));
        assert!(matches!(pump.state.pop(), Some(FrameJob::Bytes(b)) if b == vec![2]));
        assert!(matches!(pump.state.pop(), Some(FrameJob::Bytes(b)) if b == vec![3]));
        assert!(matches!(pump.state.pop(), Some(FrameJob::Tile { .. })));
        assert!(matches!(pump.state.pop(), Some(FrameJob::Tile { .. })));
        assert!(!pump.state.queue.lock().unwrap().1);
        assert!(!pump.state.queue.lock().unwrap().1);
    }
}
