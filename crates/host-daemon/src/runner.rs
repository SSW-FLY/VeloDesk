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
use velodesk_input::{create_native_injector, NoopInjector};
use velodesk_protocol::{
    host_accept_handshake, AuthChallenge, AuthProof, CandidateKind, ChromaFormat, DeviceId,
    DeviceIdentity, HandshakeInit, IceCandidate, MsgType, PacketFlags, PacketHeader,
    RelayBindPacket, RelayToken, SignalingMessage, VideoCodec, VideoFramePayload, WirePacket,
};
use velodesk_transport::{
    discover_local_lan_candidate, race_udp_hole_punch, stun_discover_reflexive, AbrConfig,
    FrameAction, SessionEvent, VeloSession,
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
                            if let Some(tx) = &status_tx {
                                let _ = tx.send(status.clone());
                            }
                            if next.cfg.signaling_url != active_signaling_url {
                                info!(
                                    old = %active_signaling_url,
                                    new = %next.cfg.signaling_url,
                                    "signaling URL changed; reconnecting immediately"
                                );
                                status.online = false;
                                if let Some(tx) = &status_tx {
                                    let _ = tx.send(status.clone());
                                }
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
                                    if let Some(tx) = &status_tx {
                                        let _ = tx.send(status.clone());
                                    }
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

                                    let mut host_candidates = Vec::new();
                                    if let Some(lan) = discover_local_lan_candidate(local_port) {
                                        host_candidates.push(lan);
                                    }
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
                                    });
                                }
                                SignalingMessage::Error { code, message } => {
                                    warn!(code, %message, "signaling error");
                                    status.last_error = Some(message);
                                    if let Some(tx) = &status_tx {
                                        let _ = tx.send(status.clone());
                                    }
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
                if let Some(tx) = &status_tx {
                    let _ = tx.send(status.clone());
                }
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

    // 1. Race IPv4 P2P UDP hole punching for 800ms; fall back seamlessly to authenticated Relay!
    let route = race_udp_hole_punch(
        socket.clone(),
        session_id,
        punch_key,
        &viewer_candidates,
        Some(relay_addr),
        Duration::from_millis(800),
    )
    .await?;

    let peer_addr = route.peer_addr;
    if route.kind == CandidateKind::Relay {
        let token_bytes = hex::decode(&relay_token_hex)?;
        let token = RelayToken::from_bytes(&token_bytes)?;
        let bind_pkt = RelayBindPacket {
            is_host: true,
            token,
        };
        socket.send_to(&bind_pkt.encode(), peer_addr).await?;
        info!(session_id, %peer_addr, "host bound to authenticated UDP relay fallback");
    } else {
        info!(session_id, %peer_addr, rtt_ms = route.rtt_ms, "host established direct IPv4 P2P route!");
    }

    // 2. Complete 1-RTT E2EE handshake (Ed25519 signed + X25519 forward-secret ChaCha20-Poly1305).
    let mut recv_buf = [0u8; 2048];
    let mut crypto = loop {
        let (n, src) = tokio::time::timeout(Duration::from_secs(5), socket.recv_from(&mut recv_buf)).await??;
        if src != peer_addr && route.kind != CandidateKind::Relay {
            continue;
        }
        if let Ok(pkt) = WirePacket::decode_plain(&recv_buf[..n]) {
            if pkt.header.msg_type == MsgType::HandshakeInit && pkt.header.session_id == session_id {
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

    let authed = loop {
        let (n, _) = tokio::time::timeout(Duration::from_secs(5), socket.recv_from(&mut recv_buf)).await??;
        if let Ok(pkt) = crypto.open(&recv_buf[..n]) {
            if pkt.header.msg_type == MsgType::AuthProof {
                let proof = AuthProof::decode(&pkt.payload)?;
                break auth_guard.verify_proof(peer_addr.ip(), crypto.auth_key(), &challenge_nonce, &proof);
            }
        }
    };

    let result_pkt = WirePacket::new(
        PacketHeader::new(MsgType::AuthResult, PacketFlags::NONE, session_id, 3, 0, 1, 0),
        vec![u8::from(authed)],
    );
    socket.send_to(&crypto.seal(&result_pkt)?, peer_addr).await?;
    if !authed {
        warn!(session_id, %peer_addr, "viewer password authentication failed");
        return Ok(());
    }
    info!(session_id, "viewer authenticated! starting high-FPS GPU streaming");

    // 4. Initialize hardware capturer + hardware encoder + input injector + VeloSession.
    let abr_cfg = match preset {
        QualityPreset::UltraSmooth => AbrConfig::default(),
        QualityPreset::CrispOffice => AbrConfig {
            max_bps: 30_000_000,
            initial_bps: 8_000_000,
            ..AbrConfig::default()
        },
        QualityPreset::LowBandwidth => AbrConfig {
            max_bps: 4_000_000,
            initial_bps: 1_500_000,
            max_fps: 30,
            ..AbrConfig::default()
        },
    };

    let mut session = VeloSession::new(crypto, abr_cfg);
    let mut capturer: Box<dyn ScreenCapturer> = match start_native_capturer(CaptureConfig::default()) {
        Ok(c) => c,
        Err(e) if use_synthetic_fallback => {
            warn!(error = %e, "native capture unavailable; falling back to synthetic test stream");
            Box::new(SyntheticCapturer::new(1280, 720))
        }
        Err(e) => return Err(Box::new(e)),
    };
    let mut injector = create_native_injector().unwrap_or_else(|_| Box::new(NoopInjector));
    let mut encoder: Option<(u16, u16, Box<dyn velodesk_codec::VideoEncoder>)> = None;
    let mut force_next_idr = true;
    let mut ltr_counter: u16 = 1;
    let start = Instant::now();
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
                        SessionEvent::KeyframeRequested(_) => {
                            force_next_idr = true;
                        }
                        _ => {}
                    }
                }
            }
        }

        tick_interval.tick().await;
        let now_ms = start.elapsed().as_millis() as u64;
        let _ = session.tick(now_ms);

        // Capture next desktop frame (non-blocking 4ms poll; handles Winlogon desktop switch cleanly!).
        let captured = match capturer.next_frame(Duration::from_millis(4)) {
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

        let (is_dirty, dirty_ratio) = match &captured {
            Some(f) => (true, f.dirty_area_ratio()),
            None => (false, 0.0),
        };

        match session.abr_mut().decide_frame(is_dirty, dirty_ratio, now_ms) {
            FrameAction::Skip => {}
            FrameAction::EncodeNormal { target_bps, .. }
            | FrameAction::EncodeRefinement {
                refinement_bps: target_bps,
                ..
            } => {
                if let Some(frame) = captured {
                    let is_refinement = !is_dirty;
                    // Recreate hardware encoder if monitor resolution changed.
                    let need_recreate = encoder
                        .as_ref()
                        .is_none_or(|(w, h, _)| *w != frame.width || *h != frame.height);
                    if need_recreate {
                        let enc = create_hardware_encoder(EncoderConfig {
                            width: frame.width,
                            height: frame.height,
                            bitrate_bps: target_bps,
                            fps: 60,
                            codec: VideoCodec::H265,
                        })?;
                        encoder = Some((frame.width, frame.height, enc));
                        force_next_idr = true;
                    }

                    if let Some((_, _, enc)) = &mut encoder {
                        if target_bps.abs_diff(last_bitrate) > 250_000 {
                            let _ = enc.set_bitrate(target_bps);
                            last_bitrate = target_bps;
                        }
                        if let Ok(encoded) = enc.encode_bgra(&frame.data, frame.stride, force_next_idr) {
                            let mut flags = PacketFlags::NONE;
                            if encoded.is_keyframe {
                                flags = flags.with(PacketFlags::KEYFRAME);
                                force_next_idr = false;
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

                            let payload = VideoFramePayload {
                                codec: encoded.codec,
                                chroma: ChromaFormat::Yuv420,
                                width: frame.width,
                                height: frame.height,
                                ltr_mark_id: ltr_mark,
                                ltr_ref_id: 0,
                                dirty_rects: frame.dirty_rects,
                                bitstream: encoded.bitstream,
                            };
                            let _ = session.send_video_frame(&payload, flags, now_ms);
                        }
                    }
                }
            }
        }

        // Flush P0 -> P1 -> P2 encrypted UDP packets!
        if let Ok(batch) = session.drain_outbound(64, now_ms) {
            for (_, datagram) in batch {
                let _ = socket.send_to(&datagram, peer_addr).await;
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
