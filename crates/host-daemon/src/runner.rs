use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use rand::RngCore;
use tokio::net::UdpSocket;
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::Message;
use tracing::{error, info, warn};
use velodesk_capture::{
    start_native_capturer, CaptureConfig, CaptureError, ScreenCapturer, SyntheticCapturer,
};
use velodesk_codec::{create_hardware_encoder, EncoderConfig};
use velodesk_input::{create_native_injector, ClipboardSync, NoopInjector, PlatformOs};
use velodesk_protocol::{
    host_accept_handshake, AuthChallenge, AuthProof, CandidateKind, ChromaFormat,
    ClipboardPayload, DeviceId, DeviceIdentity, HandshakeInit, IceCandidate, MsgType, PacketFlags,
    PacketHeader, PunchPacket, RelayBindPacket, RelayToken, SignalingMessage, VideoCodec,
    VideoFramePayload, WirePacket,
};
use velodesk_transport::{
    discover_local_lan_candidates, race_udp_hole_punch, stun_discover_reflexive, AbrConfig,
    FrameAction, Priority, SessionEvent, VeloSession,
};

use crate::config::{HostConfig, LocalAuthGuard, QualityPreset};

#[derive(Debug, Clone)]
pub struct HostRuntimeStatus {
    pub online: bool,
    pub device_id: Option<DeviceId>,
    pub temp_password: String,
    pub active_sessions: u32,
    pub last_error: Option<String>,
}

/// Live-reloadable host settings shared between the Tauri UI and background Supervisor.
#[derive(Debug, Clone)]
pub struct LiveHostSettings {
    pub cfg: HostConfig,
    pub temp_password: String,
}

/// Publishes supervisor-side status without clobbering `active_sessions`, which is owned by
/// the spawned session tasks (they increment on start and decrement on exit).
fn publish_status(
    status_tx: &Option<watch::Sender<HostRuntimeStatus>>,
    status: &mut HostRuntimeStatus,
) {
    if let Some(tx) = status_tx {
        tx.send_modify(|current| {
            status.active_sessions = current.active_sessions;
            *current = status.clone();
        });
    }
}

/// Runs the Host Supervisor loop: connects to Signaling, maintains 9-digit DeviceId,
/// hot-reloads password/quality/server edits without restart, and spawns encrypted UDP sessions.
pub async fn run_host_supervisor(
    mut settings_rx: watch::Receiver<LiveHostSettings>,
    cfg_path: PathBuf,
    status_tx: Option<watch::Sender<HostRuntimeStatus>>,
    use_synthetic_fallback: bool,
) {
    let mut current = settings_rx.borrow().clone();
    let identity = current.cfg.identity();
    let pub_hex = hex::encode(identity.public_key_bytes());

    let mut status = HostRuntimeStatus {
        online: false,
        device_id: current.cfg.device_id,
        temp_password: current.temp_password.clone(),
        active_sessions: 0,
        last_error: None,
    };

    loop {
        current = settings_rx.borrow_and_update().clone();
        let active_signaling_url = current.cfg.signaling_url.clone();
        status.temp_password = current.temp_password.clone();

        info!(url = %active_signaling_url, "connecting to VeloDesk signaling server");
        match tokio_tungstenite::connect_async(&active_signaling_url).await {
            Ok((ws, _)) => {
                let (mut ws_tx, mut ws_rx) = ws.split();

                // 1. Register with Ed25519 public key.
                let reg = SignalingMessage::Register {
                    device_id: current.cfg.device_id,
                    public_key_hex: pub_hex.clone(),
                };
                if send_ws(&mut ws_tx, &reg).await.is_err() {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    continue;
                }

                loop {
                    tokio::select! {
                        changed = settings_rx.changed() => {
                            if changed.is_err() {
                                return;
                            }
                            let next = settings_rx.borrow().clone();
                            status.temp_password = next.temp_password.clone();
                            publish_status(&status_tx, &mut status);
                            if next.cfg.signaling_url != active_signaling_url {
                                info!(
                                    old = %active_signaling_url,
                                    new = %next.cfg.signaling_url,
                                    "signaling URL changed; reconnecting immediately"
                                );
                                status.online = false;
                                publish_status(&status_tx, &mut status);
                                break;
                            }
                            current = next;
                        }
                        frame = ws_rx.next() => {
                            let Some(Ok(Message::Text(txt))) = frame else {
                                break;
                            };
                            let Ok(msg) = serde_json::from_str::<SignalingMessage>(&txt) else {
                                continue;
                            };
                            match msg {
                                SignalingMessage::RegisterChallenge {
                                    device_id,
                                    nonce_hex,
                                } => {
                                    if let Ok(nonce) = hex::decode(&nonce_hex) {
                                        let sig = identity.sign(&nonce);
                                        let verify = SignalingMessage::RegisterVerify {
                                            device_id,
                                            signature_hex: hex::encode(sig),
                                        };
                                        let _ = send_ws(&mut ws_tx, &verify).await;
                                    }
                                }
                                SignalingMessage::RegisterOk { device_id } => {
                                    current.cfg.device_id = Some(device_id);
                                    let _ = current.cfg.save(&cfg_path);
                                    status.online = true;
                                    status.device_id = Some(device_id);
                                    status.last_error = None;
                                    publish_status(&status_tx, &mut status);
                                    info!(device_id = %device_id, "VeloDesk Host ONLINE and ready");
                                }
                                SignalingMessage::SessionOffer {
                                    session_id,
                                    peer_candidates,
                                    punch_key_hex,
                                    relay_addr,
                                    relay_token_hex,
                                    ..
                                } => {
                                    // Always snapshot latest hot-reloaded passwords, quality & STUN!
                                    let live = settings_rx.borrow().clone();
                                    info!(session_id, "received incoming viewer SessionOffer");
                                    let Ok(sock) = UdpSocket::bind("0.0.0.0:0").await else {
                                        continue;
                                    };
                                    let sock = Arc::new(sock);
                                    let local_port = sock.local_addr().map(|a| a.port()).unwrap_or(0);

                                    let mut host_candidates = discover_local_lan_candidates(local_port);
                                    if let Ok(pub_addr) = stun_discover_reflexive(
                                        &sock,
                                        live.cfg.stun_server,
                                        Duration::from_millis(800),
                                    )
                                    .await
                                    {
                                        host_candidates.push(IceCandidate {
                                            kind: CandidateKind::StunReflexive,
                                            addr: pub_addr,
                                            priority: 500,
                                        });
                                    }
                                    info!(
                                        session_id,
                                        host_candidates = ?host_candidates.iter().map(|c| c.addr).collect::<Vec<_>>(),
                                        viewer_candidates = ?peer_candidates.iter().map(|c| c.addr).collect::<Vec<_>>(),
                                        "gathered ICE candidates for P2P hole punch"
                                    );

                                    let answer = SignalingMessage::SessionAnswer {
                                        session_id,
                                        host_candidates,
                                    };
                                    let _ = send_ws(&mut ws_tx, &answer).await;

                                    let id_clone = identity.clone();
                                    let temp_pw = if live.cfg.temp_password_enabled {
                                        Some(live.temp_password)
                                    } else {
                                        None
                                    };
                                    let perm_v = live.cfg.permanent_verifier();
                                    let preset = live.cfg.quality_preset;

                                    // Count this session as live from the moment it is accepted.
                                    if let Some(tx) = &status_tx {
                                        tx.send_modify(|s| {
                                            s.active_sessions = s.active_sessions.saturating_add(1);
                                        });
                                    }
                                    let session_status_tx = status_tx.clone();

                                    tokio::spawn(async move {
                                        if let Err(e) = handle_host_udp_session(
                                            sock,
                                            session_id,
                                            id_clone,
                                            temp_pw,
                                            perm_v,
                                            preset,
                                            peer_candidates,
                                            punch_key_hex,
                                            relay_addr,
                                            relay_token_hex,
                                            use_synthetic_fallback,
                                        )
                                        .await
                                        {
                                            warn!(session_id, error = %e, "host streaming session ended");
                                        }
                                        if let Some(tx) = session_status_tx {
                                            tx.send_modify(|s| {
                                                s.active_sessions =
                                                    s.active_sessions.saturating_sub(1);
                                            });
                                        }
                                    });
                                }
                                SignalingMessage::Error { code, message } => {
                                    warn!(code, %message, "signaling error");
                                    status.last_error = Some(message);
                                    publish_status(&status_tx, &mut status);
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            Err(e) => {
                error!(error = %e, "signaling connection failed; retrying in 3s");
                status.online = false;
                status.last_error = Some(e.to_string());
                publish_status(&status_tx, &mut status);
            }
        }
        // Wake early from retry sleep if user changes signaling URL in settings!
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(3)) => {}
            _ = settings_rx.changed() => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_host_udp_session(
    socket: Arc<UdpSocket>,
    session_id: u32,
    identity: DeviceIdentity,
    temp_password: Option<String>,
    perm_verifier: Option<velodesk_protocol::PasswordVerifier>,
    preset: QualityPreset,
    viewer_candidates: Vec<IceCandidate>,
    punch_key_hex: String,
    relay_addr: SocketAddr,
    relay_token_hex: String,
    use_synthetic_fallback: bool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let punch_key: [u8; 32] = hex::decode(&punch_key_hex)?
        .try_into()
        .map_err(|_| "invalid punch_key_hex")?;

    // 1. Race IPv4 LAN + STUN P2P UDP hole punching for 1200ms; fall back seamlessly to authenticated Relay!
    let route = race_udp_hole_punch(
        socket.clone(),
        session_id,
        punch_key,
        &viewer_candidates,
        Some(relay_addr),
        Duration::from_millis(1200),
    )
    .await?;

    let token_bytes = hex::decode(&relay_token_hex)?;
    let relay_token = RelayToken::from_bytes(&token_bytes)?;
    let bind_bytes = RelayBindPacket {
        is_host: true,
        token: relay_token,
    }
    .encode();

    let mut peer_addr = route.peer_addr;
    let mut bound_relay = false;
    if route.kind == CandidateKind::Relay {
        socket.send_to(&bind_bytes, relay_addr).await?;
        bound_relay = true;
        info!(session_id, %relay_addr, "host bound to authenticated UDP relay fallback");
    } else {
        info!(session_id, %peer_addr, rtt_ms = route.rtt_ms, "host established direct IPv4 P2P route!");
    }

    // 2. Complete 1-RTT E2EE handshake:
    //    - Still echoes late PunchPings so peer converges on direct P2P
    //    - Automatically binds Relay after 1.2s if direct HandshakeInit hasn't arrived (100% anti-split-brain!)
    let mut recv_buf = [0u8; 2048];
    let hs_deadline = Instant::now() + Duration::from_secs(7);
    let rescue_at = Instant::now() + Duration::from_millis(1200);
    let mut crypto = loop {
        if !bound_relay && Instant::now() >= rescue_at {
            let _ = socket.send_to(&bind_bytes, relay_addr).await;
            bound_relay = true;
            info!(session_id, %relay_addr, "host enabled automatic UDP relay rescue");
        }
        let rem = hs_deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err("host timed out waiting for viewer HandshakeInit".into());
        }
        let step = rem.min(Duration::from_millis(300));
        let Ok(Ok((n, src))) = tokio::time::timeout(step, socket.recv_from(&mut recv_buf)).await else {
            if bound_relay {
                let _ = socket.send_to(&bind_bytes, relay_addr).await;
            }
            continue;
        };
        if let Ok(pkt) = WirePacket::decode_plain(&recv_buf[..n]) {
            match pkt.header.msg_type {
                MsgType::PunchPing if pkt.header.session_id == session_id => {
                    if let Ok(ping) = PunchPacket::decode(&pkt.payload) {
                        if ping.verify(&punch_key) {
                            let pong = WirePacket::new(
                                PacketHeader::new(MsgType::PunchPong, PacketFlags::NONE, session_id, 0, 0, 1, 0),
                                ping.encode(),
                            );
                            if let Ok(raw) = pong.encode_plain() {
                                let _ = socket.send_to(&raw, src).await;
                            }
                        }
                    }
                }
                MsgType::HandshakeInit if pkt.header.session_id == session_id => {
                    peer_addr = src;
                    let init = HandshakeInit::decode(&pkt.payload)?;
                    let (resp, session_crypto) = host_accept_handshake(session_id, &identity, &init)?;
                    let resp_pkt = WirePacket::new(
                        PacketHeader::new(
                            MsgType::HandshakeResp,
                            PacketFlags::NONE,
                            session_id,
                            1,
                            0,
                            1,
                            0,
                        ),
                        resp.encode(),
                    );
                    socket.send_to(&resp_pkt.encode_plain()?, peer_addr).await?;
                    break session_crypto;
                }
                _ => {}
            }
        }
    };

    // 3. Encrypted zero-plaintext password challenge & verification (5-strike brute-force lock).
    let mut auth_guard = LocalAuthGuard::new(temp_password.as_deref(), perm_verifier);
    let mut challenge_nonce = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut challenge_nonce);
    let challenge = AuthChallenge {
        password_salt: auth_guard.primary_salt(),
        challenge_nonce,
    };
    let ch_pkt = WirePacket::new(
        PacketHeader::new(MsgType::AuthChallenge, PacketFlags::NONE, session_id, 2, 0, 1, 0),
        challenge.encode(),
    );
    socket.send_to(&crypto.seal(&ch_pkt)?, peer_addr).await?;

    let (authed, viewer_os) = loop {
        let (n, _) = tokio::time::timeout(Duration::from_secs(5), socket.recv_from(&mut recv_buf)).await??;
        if let Ok(pkt) = crypto.open(&recv_buf[..n]) {
            if pkt.header.msg_type == MsgType::AuthProof {
                let proof = AuthProof::decode(&pkt.payload)?;
                let v_os = pkt
                    .payload
                    .get(32)
                    .copied()
                    .and_then(PlatformOs::from_wire_byte);
                let ok = auth_guard.verify_proof(peer_addr.ip(), crypto.auth_key(), &challenge_nonce, &proof);
                break (ok, v_os);
            }
        }
    };

    let result_pkt = WirePacket::new(
        PacketHeader::new(MsgType::AuthResult, PacketFlags::NONE, session_id, 3, 0, 1, 0),
        vec![u8::from(authed), PlatformOs::current().to_wire_byte()],
    );
    socket.send_to(&crypto.seal(&result_pkt)?, peer_addr).await?;
    if !authed {
        warn!(session_id, %peer_addr, "viewer password authentication failed");
        return Ok(());
    }
    let is_relay = peer_addr == relay_addr;
    // Prefer HEVC (H.265) for macOS Viewers (built-in Apple VideoToolbox HW decode -> ~40% better
    // 2K clarity per Mbps!); prefer universal H.264 for Windows Viewers (zero Store-extension risk).
    let preferred_codec = match viewer_os {
        Some(PlatformOs::Windows) => VideoCodec::H264,
        _ => VideoCodec::H265,
    };
    info!(session_id, is_relay, ?viewer_os, ?preferred_codec, "viewer authenticated! starting adaptive GPU streaming");

    // 4. Initialize hardware capturer + hardware encoder + input injector + VeloSession.
    // On Relay routes, start at 30fps / 4 Mbps (up to 12 Mbps) so each frame gets 2x bits
    // instead of starving 60fps over constrained public cloud bandwidth.
    let abr_cfg = match preset {
        QualityPreset::UltraSmooth if is_relay => AbrConfig {
            min_bps: 1_200_000,
            max_bps: 12_000_000,
            initial_bps: 4_000_000,
            max_fps: 30,
            ..AbrConfig::default()
        },
        QualityPreset::UltraSmooth => AbrConfig::default(),
        QualityPreset::CrispOffice if is_relay => AbrConfig {
            min_bps: 1_500_000,
            max_bps: 14_000_000,
            initial_bps: 5_000_000,
            max_fps: 30,
            ..AbrConfig::default()
        },
        QualityPreset::CrispOffice => AbrConfig {
            max_bps: 30_000_000,
            initial_bps: 8_000_000,
            ..AbrConfig::default()
        },
        QualityPreset::LowBandwidth => AbrConfig {
            min_bps: 500_000,
            max_bps: 4_000_000,
            initial_bps: 1_500_000,
            max_fps: 30,
            ..AbrConfig::default()
        },
    };

    let mut session = VeloSession::new(crypto, abr_cfg);
    let mut capturer: Box<dyn ScreenCapturer> = match start_native_capturer(CaptureConfig::default()) {
        Ok(c) => {
            info!(session_id, "native screen capturer started");
            c
        }
        Err(e) if use_synthetic_fallback => {
            warn!(error = %e, "native capture unavailable; falling back to synthetic test stream");
            Box::new(SyntheticCapturer::new(1280, 720))
        }
        Err(e) => {
            error!(session_id, error = %e, "native screen capturer failed to start");
            return Err(Box::new(e));
        }
    };
    let mut injector = create_native_injector().unwrap_or_else(|e| {
        warn!(session_id, error = %e, "native input injector unavailable; keyboard/mouse injection disabled");
        Box::new(NoopInjector)
    });
    let mut clipboard = ClipboardSync::native();
    clipboard.snapshot_current();
    let mut last_clipboard_poll = Instant::now();
    let mut encoder: Option<(u16, u16, Box<dyn velodesk_codec::VideoEncoder>)> = None;
    let mut last_captured: Option<velodesk_capture::CapturedFrame> = None;
    let mut has_pending_dirty = false;
    let mut pending_dirty_ratio = 0.0f32;
    let mut logged_first_capture = false;
    let mut logged_first_send = false;
    let mut force_next_idr = true;
    let mut ltr_counter: u16 = 1;
    let start = Instant::now();
    let mut last_encode_at = Instant::now() - Duration::from_secs(1);
    let mut last_idr_sent = Instant::now() - Duration::from_secs(1);
    let mut last_bitrate = abr_cfg.initial_bps;

    // Stream loop: capture/encode + receive P0 inputs/NACKs/Feedback concurrently.
    let mut tick_interval = tokio::time::interval(Duration::from_millis(16));
    let mut last_rx = Instant::now();

    loop {
        if last_rx.elapsed() > Duration::from_secs(30) {
            info!(session_id, "viewer timed out (30s inactivity); closing session");
            break;
        }

        // Drain any pending incoming UDP packets (P0 input, NACK, Feedback, Keepalive).
        while let Ok((n, _)) = socket.try_recv_from(&mut recv_buf) {
            last_rx = Instant::now();
            let now_ms = start.elapsed().as_millis() as u64;
            if let Ok(events) = session.on_datagram(&recv_buf[..n], now_ms) {
                for ev in events {
                    match ev {
                        SessionEvent::Input(inp) => {
                            let _ = injector.inject(inp);
                        }
                        SessionEvent::Clipboard(clip) => match clip.decode_utf8_text() {
                            Ok(Some(text)) => {
                                if clipboard.apply_remote_text(&text) {
                                    info!(
                                        session_id,
                                        bytes = text.len(),
                                        "applied remote clipboard text on host"
                                    );
                                }
                            }
                            Ok(None) => {}
                            Err(e) => {
                                warn!(session_id, error = %e, "failed to decode remote clipboard");
                            }
                        },
                        SessionEvent::KeyframeRequested(_) => {
                            // Cooldown prevents back-to-back IDR storms from amplifying Relay congestion.
                            if last_idr_sent.elapsed() >= Duration::from_millis(450) {
                                force_next_idr = true;
                            }
                        }
                        _ => {}
                    }
                }
            }
        }

        tick_interval.tick().await;
        let now_ms = start.elapsed().as_millis() as u64;
        let _ = session.tick(now_ms);

        // Poll host OS clipboard cheaply via lock-free sequence counter (~8Hz) for Host -> Viewer sync.
        if last_clipboard_poll.elapsed() >= Duration::from_millis(120) {
            last_clipboard_poll = Instant::now();
            if let Some(text) = clipboard.poll_local_change() {
                match ClipboardPayload::from_utf8_text(&text) {
                    Ok(payload) => {
                        if let Err(e) = session.enqueue_clipboard(&payload, now_ms) {
                            warn!(session_id, error = %e, "failed to enqueue host clipboard");
                        } else {
                            info!(
                                session_id,
                                bytes = text.len(),
                                "queued host clipboard text for viewer"
                            );
                        }
                    }
                    Err(e) => {
                        warn!(session_id, error = %e, "failed to compress host clipboard");
                    }
                }
            }
        }

        // Capture next desktop frame (non-blocking 4ms poll; handles Winlogon desktop switch cleanly!).
        let poll_ms = if last_captured.is_none() { 25 } else { 4 };
        let captured = match capturer.next_frame(Duration::from_millis(poll_ms)) {
            Ok(opt) => opt,
            Err(CaptureError::DesktopSwitched) => {
                info!(session_id, "active desktop switched (lock screen <-> desktop); reinitializing capturer");
                if let Ok(new_cap) = start_native_capturer(CaptureConfig::default()) {
                    capturer = new_cap;
                    force_next_idr = true;
                }
                None
            }
            Err(_) => None,
        };

        if let Some(f) = captured {
            if !logged_first_capture {
                logged_first_capture = true;
                info!(
                    session_id,
                    width = f.width,
                    height = f.height,
                    stride = f.stride,
                    "captured first desktop frame"
                );
            }
            pending_dirty_ratio = pending_dirty_ratio.max(f.dirty_area_ratio());
            has_pending_dirty = true;
            last_captured = Some(f);
        }

        // Enforce VFR target FPS so constrained Relay links invest 2x-2.5x bits into every frame
        // instead of starving 60fps into blurry macroblocks.
        let action = if force_next_idr && last_captured.is_some() {
            FrameAction::EncodeNormal {
                target_bps: session.abr().current_bps(),
                target_fps: session.abr().current_fps(),
                fec_ratio_permille: (session.abr().current_fec_ratio() * 1000.0) as u16,
            }
        } else if has_pending_dirty {
            let eff_fps = if pending_dirty_ratio < 0.03 {
                session.abr().current_fps().min(30)
            } else {
                session.abr().current_fps()
            }
            .max(10);
            let min_interval_ms = (1000 / (eff_fps as u64)).max(16);
            if last_encode_at.elapsed().as_millis() as u64 >= min_interval_ms {
                let ratio = pending_dirty_ratio;
                has_pending_dirty = false;
                pending_dirty_ratio = 0.0;
                session.abr_mut().decide_frame(true, ratio, now_ms)
            } else {
                FrameAction::Skip
            }
        } else {
            session.abr_mut().decide_frame(false, 0.0, now_ms)
        };

        match action {
            FrameAction::Skip => {}
            FrameAction::EncodeNormal { target_bps, .. }
            | FrameAction::EncodeRefinement {
                refinement_bps: target_bps,
                ..
            } => {
                if let Some(frame) = last_captured.as_ref() {
                    let is_refinement = matches!(action, FrameAction::EncodeRefinement { .. });
                    let need_recreate = encoder
                        .as_ref()
                        .is_none_or(|(w, h, _)| *w != frame.width || *h != frame.height);
                    if need_recreate {
                        let enc = match create_hardware_encoder(EncoderConfig {
                            width: frame.width,
                            height: frame.height,
                            bitrate_bps: target_bps,
                            fps: abr_cfg.max_fps,
                            codec: preferred_codec,
                        }) {
                            Ok(e) => e,
                            Err(e) => {
                                error!(
                                    session_id,
                                    width = frame.width,
                                    height = frame.height,
                                    error = %e,
                                    "video encoder creation failed"
                                );
                                return Err(Box::new(e));
                            }
                        };
                        let (enc_w, enc_h) = enc.output_size();
                        info!(
                            session_id,
                            codec = ?enc.codec(),
                            src_w = frame.width,
                            src_h = frame.height,
                            enc_w,
                            enc_h,
                            "video encoder ready"
                        );
                        encoder = Some((frame.width, frame.height, enc));
                        force_next_idr = true;
                    }

                    if let Some((_, _, enc)) = &mut encoder {
                        if target_bps.abs_diff(last_bitrate) > 250_000 {
                            let _ = enc.set_bitrate(target_bps);
                            last_bitrate = target_bps;
                        }
                        // On constrained links (< 8 Mbps), force a clean high-bitrate refresh frame once
                        // after 200ms of stillness so residual motion compression blur is completely wiped!
                        let request_kf = force_next_idr
                            || (is_refinement
                                && session.abr().current_bps() < 8_000_000
                                && last_idr_sent.elapsed() >= Duration::from_millis(600));
                        match enc.encode_bgra(&frame.data, frame.stride, request_kf) {
                            Ok(encoded) => {
                                last_encode_at = Instant::now();
                                let (enc_w, enc_h) = enc.output_size();
                                let mut flags = PacketFlags::NONE;
                                if encoded.is_keyframe {
                                    flags = flags.with(PacketFlags::KEYFRAME);
                                    force_next_idr = false;
                                    last_idr_sent = Instant::now();
                                }
                                if is_refinement {
                                    flags = flags.with(PacketFlags::REFINEMENT);
                                }
                                let ltr_mark = if encoded.is_keyframe {
                                    let id = ltr_counter;
                                    ltr_counter = ltr_counter.wrapping_add(1).max(1);
                                    id
                                } else {
                                    0
                                };

                                if !logged_first_send {
                                    logged_first_send = true;
                                    info!(
                                        session_id,
                                        codec = ?encoded.codec,
                                        enc_w,
                                        enc_h,
                                        bytes = encoded.bitstream.len(),
                                        is_keyframe = encoded.is_keyframe,
                                        "sending first encoded video frame to viewer"
                                    );
                                }
                                let payload = VideoFramePayload {
                                    codec: encoded.codec,
                                    chroma: ChromaFormat::Yuv420,
                                    width: enc_w,
                                    height: enc_h,
                                    ltr_mark_id: ltr_mark,
                                    ltr_ref_id: 0,
                                    dirty_rects: frame.dirty_rects.clone(),
                                    bitstream: encoded.bitstream,
                                };
                                if let Err(e) = session.send_video_frame(&payload, flags, now_ms) {
                                    warn!(session_id, error = %e, "send_video_frame failed");
                                }
                            }
                            Err(e) => {
                                warn!(session_id, error = %e, "encode_bgra skipped/priming frame");
                            }
                        }
                    }
                }
            }
        }

        // Flush P0 -> P1 -> P2 encrypted UDP packets with timer-safe micro-pacing (uses QPC/Instant
        // instead of tokio::time::sleep(1ms), avoiding Windows' 15.6ms timer tick stalling 2K IDRs!).
        if let Ok(batch) = session.drain_outbound(256, now_ms) {
            let media_cnt = batch.iter().filter(|(p, _)| *p != Priority::P0Control).count();
            let media_burst_cap = if is_relay { 6usize } else { 16usize };
            let total_bursts = media_cnt.div_ceil(media_burst_cap);
            let max_pacing_us: u64 = if is_relay { 8_000 } else { 3_000 };
            let spacing_us = if total_bursts > 1 {
                (max_pacing_us / (total_bursts as u64)).clamp(150, 700)
            } else {
                0
            };
            let pacing_deadline = Instant::now() + Duration::from_micros(max_pacing_us);
            let mut media_since_yield = 0usize;
            for (prio, datagram) in batch {
                let _ = socket.send_to(&datagram, peer_addr).await;
                if prio != Priority::P0Control && spacing_us > 0 {
                    media_since_yield += 1;
                    if media_since_yield >= media_burst_cap {
                        media_since_yield = 0;
                        let now = Instant::now();
                        if now < pacing_deadline {
                            let next = (now + Duration::from_micros(spacing_us)).min(pacing_deadline);
                            while Instant::now() < next {
                                tokio::task::yield_now().await;
                                std::hint::spin_loop();
                            }
                        }
                    }
                }
            }
        }
    }

    Ok(())
}

async fn send_ws<S>(sink: &mut S, msg: &SignalingMessage) -> Result<(), ()>
where
    S: SinkExt<Message> + Unpin,
{
    let json = serde_json::to_string(msg).map_err(|_| ())?;
    sink.send(Message::Text(json.into())).await.map_err(|_| ())
}
