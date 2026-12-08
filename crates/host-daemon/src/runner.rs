use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use rand::RngCore;
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;
use tracing::{error, info, warn};
use velodesk_capture::{
    enumerate_displays, start_native_capturer, CaptureConfig, CaptureError, PixelFormat,
    ScreenCapturer, SyntheticCapturer,
};
use velodesk_codec::{
    create_hardware_encoder_for_surface, platform_supports_loss_resilient, EncodeRequest,
    EncoderConfig, VideoEncoder,
};
use velodesk_input::{create_native_injector, ClipboardSync, NoopInjector, PlatformOs};
use velodesk_protocol::{
    chroma_flags, codec_flags, feature_flags, host_accept_handshake, split_annexb_vcl_slices,
    AuthChallenge, AuthProof, CandidateKind, ChromaFormat, ClipboardPayload, CursorUpdate,
    DeviceId, DeviceIdentity, DirtyRect, DisplayConfigMsg, DisplayDescriptor, HandshakeInit,
    IceCandidate, InputEvent, MsgType, PacketFlags, PacketHeader, PunchPacket, RelayBindPacket,
    RelayToken, ScalingMode, SessionCapabilities, SignalingMessage, SpecialAction, VideoCodec,
    VideoFramePayload, VideoSlicePayload, WirePacket, LAN_UDP_PACKET_LEN,
};
use velodesk_transport::{
    bind_tuned_udp_socket, discover_local_lan_candidates, race_udp_hole_punch,
    stun_discover_reflexive, AbrConfig, BatchSocket, Pacer, RecvBatch, SessionEvent, VeloSession,
    DEFAULT_UDP_SOCKET_BUF_BYTES,
};

use crate::config::{AuthLockoutTable, HostConfig, LocalAuthGuard, QualityPreset};
use crate::recovery::{LtrBook, RecoveryAction, RecoveryPolicy};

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

#[derive(Debug, Clone, Copy)]
struct EncodeControl {
    codec: VideoCodec,
    chroma: ChromaFormat,
    full_range: bool,
    is_relay: bool,
    display_id: u32,
    scaling_mode: ScalingMode,
    viewport_width: u16,
    viewport_height: u16,
    drs_scale_pct: u8,
    slices_per_frame: u8,
    target_bps: u32,
    max_bps: u32,
    current_fps: u8,
    max_fps: u8,
    refinement_delay_ms: u64,
    idr_generation: u64,
    /// Run the encoder with Long Term References (slower, but losses resync without IDRs).
    loss_resilient: bool,
    /// Latest LTR ID the viewer confirmed (acknowledged to the encoder).
    ltr_ack_id: u16,
    /// Bumped to request an LTR refresh from `ltr_refresh_id`.
    ltr_refresh_generation: u64,
    ltr_refresh_id: u16,
    shutdown: bool,
}

struct HostSessionState {
    active_display_id: u32,
    negotiated_codec: VideoCodec,
    negotiated_chroma: ChromaFormat,
    negotiated_full_range: bool,
    negotiated_max_fps: u8,
    negotiated_slices: u8,
    scaling_mode: ScalingMode,
    viewport_width: u16,
    viewport_height: u16,
    drs_scale_pct: u8,
    last_drs_change: Instant,
    idr_generation: u64,
    recovery: RecoveryPolicy,
    /// Set by the encode worker: the running encoder emits LTR frames.
    encoder_ltr: Arc<AtomicBool>,
    /// Cleared by the encode worker if the hardware encoder does not support LTR even when requested.
    ltr_supported: Arc<AtomicBool>,
    ltr_ack_id: u16,
    ltr_refresh_generation: u64,
    ltr_refresh_id: u16,
}

enum WorkerMsg {
    Video(EncodedFrameMsg),
    Cursor(CursorUpdate),
}

struct EncodedFrameMsg {
    native_width: u16,
    native_height: u16,
    width: u16,
    height: u16,
    codec: VideoCodec,
    chroma: ChromaFormat,
    full_range: bool,
    is_keyframe: bool,
    is_refinement: bool,
    /// LTR ID of this frame (0 if it is not a Long Term Reference).
    ltr_mark_id: u16,
    /// LTR refresh frame predicted from the viewer-confirmed LTR `ltr_ref_id`.
    ltr_refresh: bool,
    ltr_ref_id: u16,
    /// When the encoded screen content was freshly captured (`None` when re-encoding an old frame,
    /// e.g. static refinement, idle IDR, or idle LTR refresh).
    captured_at: Option<Instant>,
    dirty_rects: Vec<DirtyRect>,
    bitstream: Bytes,
}

fn local_host_capabilities(max_fps: u8) -> SessionCapabilities {
    #[cfg(target_os = "windows")]
    let codecs = codec_flags::H264 | codec_flags::H265 | codec_flags::AV1;
    #[cfg(not(target_os = "windows"))]
    let codecs = codec_flags::H264 | codec_flags::H265;

    #[cfg(target_os = "windows")]
    let chromas = chroma_flags::YUV420_8 | chroma_flags::YUV420_10 | chroma_flags::YUV444_8;
    #[cfg(target_os = "macos")]
    let chromas = chroma_flags::YUV420_8 | chroma_flags::YUV420_10 | chroma_flags::YUV422_10;
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let chromas = chroma_flags::YUV420_8 | chroma_flags::YUV420_10;

    #[cfg(target_os = "windows")]
    let features = feature_flags::STRIPED_FEC
        | feature_flags::DYNAMIC_RESOLUTION
        | feature_flags::HARDWARE_CURSOR
        | feature_flags::INTRA_REFRESH
        | feature_flags::LTR_RECOVERY
        | feature_flags::SLICE_STREAMING
        | feature_flags::FULL_RANGE_COLOR;
    #[cfg(target_os = "macos")]
    let features = {
        let mut f = feature_flags::STRIPED_FEC
            | feature_flags::DYNAMIC_RESOLUTION
            | feature_flags::LTR_RECOVERY
            | feature_flags::SLICE_STREAMING
            | feature_flags::FULL_RANGE_COLOR;
        if velodesk_capture::macos::cursor_capture_available() {
            f |= feature_flags::HARDWARE_CURSOR;
        }
        f
    };
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let features = feature_flags::STRIPED_FEC
        | feature_flags::DYNAMIC_RESOLUTION
        | feature_flags::SLICE_STREAMING;

    SessionCapabilities {
        codecs,
        chromas,
        features,
        max_width: 5120,
        max_height: 2880,
        max_fps,
        viewport_width: 0,
        viewport_height: 0,
        scale_factor_x100: 100,
        scaling_mode: ScalingMode::Native,
        platform_os: PlatformOs::current().to_wire_byte(),
    }
}

fn build_display_list_msg(requested_active_id: u32) -> (u32, DisplayConfigMsg) {
    let raw = enumerate_displays();
    let displays: Vec<DisplayDescriptor> = raw
        .iter()
        .map(|d| DisplayDescriptor {
            id: d.id,
            width: d.width,
            height: d.height,
            scale_factor_x100: (d.scale_factor * 100.0).round().clamp(100.0, 400.0) as u16,
            is_primary: d.is_primary,
        })
        .collect();
    let active_id = if requested_active_id != 0 && displays.iter().any(|d| d.id == requested_active_id) {
        requested_active_id
    } else {
        displays
            .iter()
            .find(|d| d.is_primary)
            .or_else(|| displays.first())
            .map(|d| d.id)
            .unwrap_or(0)
    };
    (
        active_id,
        DisplayConfigMsg::DisplayList {
            active_display_id: active_id,
            displays,
        },
    )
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
    let auth_lockout = AuthLockoutTable::new();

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
                                    let live = settings_rx.borrow().clone();
                                    info!(session_id, "received incoming viewer SessionOffer");
                                    let Ok(sock) = bind_tuned_udp_socket(
                                        "0.0.0.0:0".parse().unwrap(),
                                        DEFAULT_UDP_SOCKET_BUF_BYTES,
                                    ) else {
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

                                    if let Some(tx) = &status_tx {
                                        tx.send_modify(|s| {
                                            s.active_sessions = s.active_sessions.saturating_add(1);
                                        });
                                    }
                                     let session_status_tx = status_tx.clone();
                                     let session_lockout = auth_lockout.clone();

                                     tokio::spawn(async move {
                                         if let Err(e) = handle_host_udp_session(
                                             sock,
                                             session_id,
                                             id_clone,
                                             temp_pw,
                                             perm_v,
                                             session_lockout,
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
    auth_lockout: Arc<AuthLockoutTable>,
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

    // 2. Complete 1-RTT E2EE v2 handshake (negotiates hardware AES-128-GCM / ChaCha20).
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

    // 3. Encrypted zero-plaintext password challenge & verification (supervisor-shared 5-strike lock).
    let mut auth_guard =
        LocalAuthGuard::with_lockout(temp_password.as_deref(), perm_verifier, auth_lockout);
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
    // Initial codec before capability message arrives; refined immediately upon DisplayConfig::Capabilities!
    let initial_codec = match viewer_os {
        Some(PlatformOs::Windows) => VideoCodec::H264,
        _ => VideoCodec::H265,
    };

    // High-ceiling BPP-driven ABR presets for native 4K@60~120fps on LAN/P2P + crisp Relay fallback.
    let abr_cfg = match preset {
        QualityPreset::UltraSmooth if is_relay => AbrConfig {
            min_bps: 1_200_000,
            max_bps: 20_000_000,
            initial_bps: 5_000_000,
            max_fps: 60,
            idle_refinement_delay_ms: 200,
        },
        QualityPreset::UltraSmooth => AbrConfig {
            min_bps: 1_500_000,
            max_bps: 100_000_000,
            initial_bps: 12_000_000,
            max_fps: 120,
            idle_refinement_delay_ms: 180,
        },
        QualityPreset::CrispOffice if is_relay => AbrConfig {
            min_bps: 1_500_000,
            max_bps: 24_000_000,
            initial_bps: 6_000_000,
            max_fps: 60,
            idle_refinement_delay_ms: 180,
        },
        QualityPreset::CrispOffice => AbrConfig {
            min_bps: 2_000_000,
            max_bps: 150_000_000,
            initial_bps: 16_000_000,
            max_fps: 120,
            idle_refinement_delay_ms: 160,
        },
        QualityPreset::LowBandwidth => AbrConfig {
            min_bps: 500_000,
            max_bps: 4_000_000,
            initial_bps: 1_500_000,
            max_fps: 30,
            idle_refinement_delay_ms: 220,
        },
    };

    let host_caps = local_host_capabilities(abr_cfg.max_fps);
    let cipher_suite = crypto.cipher_suite();
    info!(
        session_id,
        is_relay,
        ?cipher_suite,
        ?viewer_os,
        ?initial_codec,
        max_bps = abr_cfg.max_bps,
        max_fps = abr_cfg.max_fps,
        "viewer authenticated! launching decoupled capture/encode + high-throughput network pipeline"
    );

    let mut session = VeloSession::new(crypto, abr_cfg);
    let _ = session.send_display_config(&DisplayConfigMsg::Capabilities(host_caps), 0);
    let (initial_display_id, initial_display_list) = build_display_list_msg(0);
    let _ = session.send_display_config(&initial_display_list, 0);
    if !is_relay {
        let _ = session.probe_mtu(LAN_UDP_PACKET_LEN as u16, 0);
    }

    // Input injection runs on its own bounded thread: a slow OS injection call (or a blocked
    // desktop switch) must never delay receiving, NACK handling, paced sending, or session teardown.
    let (input_tx, input_rx) = std::sync::mpsc::sync_channel::<InputEvent>(256);
    let input_shutdown = Arc::new(AtomicBool::new(false));
    let input_shutdown_worker = input_shutdown.clone();
    let input_thread = std::thread::Builder::new()
        .name(format!("velodesk-input-{session_id}"))
        .spawn(move || {
            let mut injector = create_native_injector().unwrap_or_else(|e| {
                warn!(session_id, error = %e, "native input injector unavailable; keyboard/mouse injection disabled");
                Box::new(NoopInjector)
            });
            while let Ok(ev) = input_rx.recv() {
                if input_shutdown_worker.load(Ordering::Acquire) {
                    break;
                }
                let _ = injector.inject(ev);
            }
        })?;
    let mut clipboard = ClipboardSync::native();
    clipboard.snapshot_current();
    let mut last_clipboard_poll = Instant::now();

    let ltr_capable = platform_supports_loss_resilient();
    // Decoupled capture + hardware encode OS thread so blocking capture/encode never stalls
    // P0 input injection, NACK retransmissions, or sub-millisecond UDP packet pacing!
    let (ctrl_tx, ctrl_rx) = watch::channel(EncodeControl {
        codec: initial_codec,
        chroma: ChromaFormat::Yuv420,
        full_range: false,
        is_relay,
        display_id: initial_display_id,
        scaling_mode: ScalingMode::Native,
        viewport_width: 0,
        viewport_height: 0,
        drs_scale_pct: 100,
        slices_per_frame: 1,
        target_bps: abr_cfg.initial_bps,
        max_bps: abr_cfg.max_bps,
        current_fps: abr_cfg.max_fps,
        max_fps: abr_cfg.max_fps,
        refinement_delay_ms: abr_cfg.idle_refinement_delay_ms,
        idr_generation: 1,
        loss_resilient: is_relay && ltr_capable,
        ltr_ack_id: 0,
        ltr_refresh_generation: 0,
        ltr_refresh_id: 0,
        shutdown: false,
    });
    let (encoded_tx, mut encoded_rx) = mpsc::channel::<WorkerMsg>(8);
    let encoder_ltr = Arc::new(AtomicBool::new(false));
    let encoder_ltr_worker = encoder_ltr.clone();
    let ltr_supported = Arc::new(AtomicBool::new(ltr_capable));
    let ltr_supported_worker = ltr_supported.clone();

    let enc_thread = std::thread::Builder::new()
        .name(format!("velodesk-enc-{session_id}"))
        .spawn(move || {
            run_capture_encode_worker(
                session_id,
                use_synthetic_fallback,
                ctrl_rx,
                encoded_tx,
                encoder_ltr_worker,
                ltr_supported_worker,
            );
        })?;

    let start = Instant::now();
    let mut last_rx = Instant::now();
    let mut last_relay_rebind = Instant::now();
    let mut logged_first_send = false;
    let mut hs_state = HostSessionState {
        active_display_id: initial_display_id,
        negotiated_codec: initial_codec,
        negotiated_chroma: ChromaFormat::Yuv420,
        negotiated_full_range: false,
        negotiated_max_fps: abr_cfg.max_fps,
        negotiated_slices: 1,
        scaling_mode: ScalingMode::Native,
        viewport_width: 0,
        viewport_height: 0,
        drs_scale_pct: 100,
        last_drs_change: Instant::now() - Duration::from_secs(5),
        idr_generation: 1,
        recovery: RecoveryPolicy::new(is_relay, ltr_capable),
        encoder_ltr,
        ltr_supported,
        ltr_ack_id: 0,
        ltr_refresh_generation: 0,
        ltr_refresh_id: 0,
    };

    // 5ms lightweight maintenance tick (never throttles 60/120fps event-driven capture or P0 receive!).
    let mut tick_interval = tokio::time::interval(Duration::from_millis(5));
    tick_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // Batched UDP I/O (GSO/GRO, recvmmsg, USO/URO where available) and a leaky-bucket pacer.
    let batch_sock = BatchSocket::new(socket.clone())?;
    let mut rx_batch = RecvBatch::new(batch_sock.gro_segments());
    let mut pacer = Pacer::new(Pacer::MIN_RATE_BPS);
    info!(
        session_id,
        gso_segments = batch_sock.max_gso_segments(),
        gro_segments = batch_sock.gro_segments(),
        "UDP batching capabilities"
    );

    // Flush initial Capabilities + DisplayList + PMTUD probe immediately.
    let mut pace_at =
        flush_outbound(&batch_sock, peer_addr, &mut session, &mut pacer, &start).await;

    loop {
        if last_rx.elapsed() > Duration::from_secs(30) {
            info!(session_id, "viewer timed out (30s inactivity); closing session");
            break;
        }

        tokio::select! {
            biased;

            // 1. Highest priority: incoming UDP datagrams (P0 input, NACK, Feedback, Capabilities, PMTUD),
            // read in batches.
            recv = batch_sock.recv(&mut rx_batch) => {
                if recv.is_ok() {
                    rx_batch.for_each(|datagram, _| {
                        let now_ms = start.elapsed().as_millis() as u64;
                        process_host_datagram(
                            datagram,
                            now_ms,
                            &mut session,
                            &mut last_rx,
                            &input_tx,
                            &mut clipboard,
                            &mut hs_state,
                            &host_caps,
                            &ctrl_tx,
                            session_id,
                        );
                    });
                }
            }

            // Pacer budget available again for queued media.
            _ = tokio::time::sleep_until(pace_at.unwrap_or_else(tokio::time::Instant::now)), if pace_at.is_some() => {}

            // 2. Freshly encoded video frame or hardware cursor update from dedicated capture/encode OS thread.
            maybe_msg = encoded_rx.recv() => {
                let Some(worker_msg) = maybe_msg else {
                    warn!(session_id, "capture/encode worker exited; closing session");
                    break;
                };
                let now_ms = start.elapsed().as_millis() as u64;
                match worker_msg {
                    WorkerMsg::Cursor(cursor) => {
                        if let Err(e) = session.enqueue_cursor(&cursor, now_ms) {
                            warn!(session_id, error = %e, "enqueue_cursor failed");
                        }
                    }
                    WorkerMsg::Video(enc_msg) => {
                        // Anchor ABR geometry to NATIVE display dimensions so closed-loop DRS never oscillates!
                        session
                            .abr_mut()
                            .set_video_geometry(enc_msg.native_width, enc_msg.native_height);

                        let mut flags = PacketFlags::NONE;
                        if enc_msg.is_keyframe {
                            flags = flags.with(PacketFlags::KEYFRAME);
                        }
                        if enc_msg.is_refinement {
                            flags = flags.with(PacketFlags::REFINEMENT);
                        }
                        if enc_msg.ltr_refresh {
                            flags = flags.with(PacketFlags::LTR_RECOVERY);
                        }
                        if enc_msg.full_range {
                            flags = flags.with(PacketFlags::FULL_RANGE);
                        }
                        let ltr_mark = enc_msg.ltr_mark_id;
                        // Only fresh captures carry host capture-to-send latency; re-encoding an
                        // older frame (refinement, idle IDR, idle LTR refresh) reports 0.
                        let host_latency_us = enc_msg.captured_at.map_or(0, |captured_at| {
                            captured_at.elapsed().as_micros().clamp(1, u32::MAX as u128) as u32
                        });
                        let ltr_ref = if enc_msg.ltr_refresh { enc_msg.ltr_ref_id } else { 0 };

                        if !logged_first_send {
                            logged_first_send = true;
                            info!(
                                session_id,
                                codec = ?enc_msg.codec,
                                chroma = ?enc_msg.chroma,
                                enc_w = enc_msg.width,
                                enc_h = enc_msg.height,
                                bytes = enc_msg.bitstream.len(),
                                is_keyframe = enc_msg.is_keyframe,
                                mtu = session.video_mtu(),
                                "sending first encoded video frame to viewer"
                            );
                        }

                        // Sub-frame slice streaming: if multi-slice mode is negotiated and the GPU
                        // emitted >=2 independent Annex-B VCL slices, transmit each slice with its
                        // own Striped SIMD RS-FEC block immediately!
                        let maybe_slices = if hs_state.negotiated_slices >= 2 {
                            split_annexb_vcl_slices(&enc_msg.bitstream, enc_msg.codec)
                        } else {
                            None
                        };

                        if let Some(slices) = maybe_slices {
                            let pic_id = session.next_slice_picture_id();
                            let slice_count = slices.len().min(u8::MAX as usize) as u8;
                            for (idx, slice_bytes) in slices.into_iter().take(slice_count as usize).enumerate() {
                                let slice_payload = VideoSlicePayload {
                                    picture_id: pic_id,
                                    slice_idx: idx as u8,
                                    slice_count,
                                    frame: VideoFramePayload {
                                        codec: enc_msg.codec,
                                        chroma: enc_msg.chroma,
                                        width: enc_msg.width,
                                        height: enc_msg.height,
                                        ltr_mark_id: if idx == 0 { ltr_mark } else { 0 },
                                        ltr_ref_id: if idx == 0 { ltr_ref } else { 0 },
                                        host_latency_us: if idx == 0 { host_latency_us } else { 0 },
                                        dirty_rects: if idx == 0 {
                                            enc_msg.dirty_rects.clone()
                                        } else {
                                            Vec::new()
                                        },
                                        bitstream: slice_bytes,
                                    },
                                };
                                if let Err(e) = session.send_video_slice(&slice_payload, flags, now_ms) {
                                    warn!(session_id, slice = idx, error = %e, "send_video_slice failed");
                                    // The picture went out incomplete: restart the chain with an IDR.
                                    hs_state.idr_generation = hs_state.idr_generation.wrapping_add(1);
                                    break;
                                }
                            }
                        } else {
                            let payload = VideoFramePayload {
                                codec: enc_msg.codec,
                                chroma: enc_msg.chroma,
                                width: enc_msg.width,
                                height: enc_msg.height,
                                ltr_mark_id: ltr_mark,
                                ltr_ref_id: ltr_ref,
                                host_latency_us,
                                dirty_rects: enc_msg.dirty_rects,
                                bitstream: enc_msg.bitstream,
                            };
                            if let Err(e) = session.send_video_frame(&payload, flags, now_ms) {
                                warn!(session_id, error = %e, "send_video_frame failed");
                                // Later P-frames would reference the unsent frame: force an IDR.
                                hs_state.idr_generation = hs_state.idr_generation.wrapping_add(1);
                            }
                        }
                    }
                }
            }

            // 3. Lightweight 5ms maintenance tick (session timers, relay NAT rebind, clipboard poll).
            _ = tick_interval.tick() => {
                let now_ms = start.elapsed().as_millis() as u64;
                let _ = session.tick(now_ms);

                // Relay NAT-rebind self-healing: if traffic goes silent for >=4s over relay,
                // re-send signed RelayBindPacket (throttled every 2s) so relay updates our NAT port.
                if is_relay
                    && last_rx.elapsed() >= Duration::from_secs(4)
                    && last_relay_rebind.elapsed() >= Duration::from_secs(2)
                {
                    last_relay_rebind = Instant::now();
                    let _ = socket.send_to(&bind_bytes, relay_addr).await;
                    tracing::debug!(session_id, "host re-sent RelayBindPacket after 4s silence");
                }

                if last_clipboard_poll.elapsed() >= Duration::from_millis(120) {
                    last_clipboard_poll = Instant::now();
                    if let Some(text) = clipboard.poll_local_change() {
                        match ClipboardPayload::from_utf8_text(&text) {
                            Ok(payload) => {
                                if let Err(e) = session.enqueue_clipboard(&payload, now_ms) {
                                    warn!(session_id, error = %e, "failed to enqueue host clipboard");
                                } else {
                                    info!(session_id, bytes = text.len(), "queued host clipboard text for viewer");
                                }
                            }
                            Err(e) => warn!(session_id, error = %e, "failed to compress host clipboard"),
                        }
                    }
                }
            }
        }

        // Closed-loop DRS: update resolution scale with 2s cooldown to avoid rapid resizes.
        let rec_drs_pct = (session.abr().recommended_drs_scale() * 100.0)
            .round()
            .clamp(50.0, 100.0) as u8;
        if rec_drs_pct != hs_state.drs_scale_pct
            && hs_state.last_drs_change.elapsed() >= Duration::from_secs(2)
        {
            info!(
                session_id,
                old_pct = hs_state.drs_scale_pct,
                new_pct = rec_drs_pct,
                bps = session.abr().current_bps(),
                "closed-loop DRS adjusted stream resolution scale"
            );
            hs_state.drs_scale_pct = rec_drs_pct;
            hs_state.last_drs_change = Instant::now();
        }

        if !hs_state.ltr_supported.load(Ordering::Acquire) {
            hs_state.recovery.disable_ltr();
        }
        let loss_resilient = hs_state.recovery.poll(Instant::now());
        if loss_resilient != ctrl_tx.borrow().loss_resilient {
            info!(
                session_id,
                loss_resilient,
                "switching encoder mode (LTR loss recovery {})",
                if loss_resilient { "on" } else { "off" }
            );
        }

        // Push latest ABR / DRS / viewport / display / chroma parameters to the capture/encode worker.
        ctrl_tx.send_modify(|c| {
            c.codec = hs_state.negotiated_codec;
            c.chroma = hs_state.negotiated_chroma;
            c.full_range = hs_state.negotiated_full_range;
            c.display_id = hs_state.active_display_id;
            c.scaling_mode = hs_state.scaling_mode;
            c.viewport_width = hs_state.viewport_width;
            c.viewport_height = hs_state.viewport_height;
            c.drs_scale_pct = hs_state.drs_scale_pct;
            c.slices_per_frame = hs_state.negotiated_slices;
            c.target_bps = session.abr().current_bps();
            c.current_fps = session.abr().current_fps();
            c.max_fps = hs_state.negotiated_max_fps;
            c.idr_generation = hs_state.idr_generation;
            c.loss_resilient = loss_resilient;
            c.ltr_ack_id = hs_state.ltr_ack_id;
            c.ltr_refresh_generation = hs_state.ltr_refresh_generation;
            c.ltr_refresh_id = hs_state.ltr_refresh_id;
        });

        // Send control immediately and media as the pacer allows; the loop never blocks on pacing.
        pace_at = flush_outbound(&batch_sock, peer_addr, &mut session, &mut pacer, &start).await;
    }

    ctrl_tx.send_modify(|c| c.shutdown = true);
    input_shutdown.store(true, Ordering::Release);
    drop(encoded_rx);
    drop(input_tx);
    let _ = tokio::task::spawn_blocking(move || {
        let _ = input_thread.join();
    })
    .await;
    let _ = tokio::task::spawn_blocking(move || {
        let _ = enc_thread.join();
    })
    .await;

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn process_host_datagram(
    buf: &mut [u8],
    now_ms: u64,
    session: &mut VeloSession,
    last_rx: &mut Instant,
    input_tx: &std::sync::mpsc::SyncSender<InputEvent>,
    clipboard: &mut ClipboardSync,
    state: &mut HostSessionState,
    host_caps: &SessionCapabilities,
    ctrl_tx: &watch::Sender<EncodeControl>,
    session_id: u32,
) {
    if let Ok(events) = session.on_datagram_in_place(buf, now_ms) {
        *last_rx = Instant::now();
        for ev in events {
            match ev {
                SessionEvent::Input(InputEvent::Special {
                    action: SpecialAction::SwitchDisplay,
                    ..
                }) => {
                    let displays = enumerate_displays();
                    if displays.len() >= 2 {
                        let cur_idx = displays
                            .iter()
                            .position(|d| d.id == state.active_display_id)
                            .unwrap_or(0);
                        let next_id = displays[(cur_idx + 1) % displays.len()].id;
                        state.active_display_id = next_id;
                        state.idr_generation = state.idr_generation.wrapping_add(1);
                        let (resolved_id, list_msg) = build_display_list_msg(next_id);
                        state.active_display_id = resolved_id;
                        let _ = session.send_display_config(&list_msg, now_ms);
                        ctrl_tx.send_modify(|c| {
                            c.display_id = resolved_id;
                            c.idr_generation = state.idr_generation;
                        });
                        info!(session_id, display_id = resolved_id, "cycled active host display");
                    }
                }
                SessionEvent::Input(inp) => match input_tx.try_send(inp) {
                    Ok(()) => {}
                    Err(_) => {
                        tracing::debug!(session_id, "input injection queue full; dropped stale event");
                    }
                },
                SessionEvent::Clipboard(clip) => match clip.decode_utf8_text() {
                    Ok(Some(text)) => {
                        if clipboard.apply_remote_text(&text) {
                            info!(session_id, bytes = text.len(), "applied remote clipboard text on host");
                        }
                    }
                    Ok(None) => {}
                    Err(e) => warn!(session_id, error = %e, "failed to decode remote clipboard"),
                },
                SessionEvent::KeyframeRequested(req) => {
                    let encoder_ltr = state.encoder_ltr.load(Ordering::Acquire);
                    match state.recovery.on_resync_request(
                        req.preferred_ltr_id,
                        encoder_ltr,
                        Instant::now(),
                    ) {
                        RecoveryAction::None => {}
                        RecoveryAction::Idr => {
                            state.idr_generation = state.idr_generation.wrapping_add(1);
                        }
                        RecoveryAction::LtrRefresh(ltr_id) => {
                            state.ltr_refresh_id = ltr_id;
                            state.ltr_refresh_generation =
                                state.ltr_refresh_generation.wrapping_add(1);
                        }
                    }
                }
                SessionEvent::FeedbackReceived(fb) => {
                    state.ltr_ack_id = fb.acked_ltr_id;
                }
                SessionEvent::DisplayConfig(DisplayConfigMsg::Capabilities(viewer_caps)) => {
                    let neg = SessionCapabilities::negotiate(host_caps, &viewer_caps);
                    state.negotiated_codec = neg.codec;
                    state.negotiated_max_fps = neg.max_fps;
                    state.negotiated_full_range =
                        (neg.features & feature_flags::FULL_RANGE_COLOR) != 0;
                    state.scaling_mode = neg.scaling_mode;
                    if neg.viewport_width > 0 && neg.viewport_height > 0 {
                        state.viewport_width = neg.viewport_width;
                        state.viewport_height = neg.viewport_height;
                    }
                    let slice_ok =
                        (host_caps.features & viewer_caps.features & feature_flags::SLICE_STREAMING)
                            != 0;
                    state.negotiated_slices = if slice_ok { 4 } else { 1 };
                    session.abr_mut().set_max_fps(neg.max_fps);
                    ctrl_tx.send_modify(|c| {
                        c.codec = neg.codec;
                        c.full_range = state.negotiated_full_range;
                        c.scaling_mode = state.scaling_mode;
                        c.viewport_width = state.viewport_width;
                        c.viewport_height = state.viewport_height;
                        c.max_fps = neg.max_fps;
                        c.slices_per_frame = state.negotiated_slices;
                        c.current_fps = session.abr().current_fps();
                    });
                    info!(
                        session_id,
                        codec = ?neg.codec,
                        chroma = ?neg.chroma,
                        full_range = state.negotiated_full_range,
                        scaling_mode = ?state.scaling_mode,
                        slices = state.negotiated_slices,
                        max_fps = neg.max_fps,
                        viewport_w = state.viewport_width,
                        viewport_h = state.viewport_height,
                        "negotiated session capabilities with viewer"
                    );
                }
                SessionEvent::DisplayConfig(DisplayConfigMsg::ViewportUpdate {
                    viewport_width,
                    viewport_height,
                    scaling_mode,
                    max_fps,
                    ..
                }) => {
                    let cap = max_fps.clamp(15, host_caps.max_fps);
                    state.negotiated_max_fps = cap;
                    state.scaling_mode = scaling_mode;
                    if viewport_width > 0 && viewport_height > 0 {
                        state.viewport_width = viewport_width;
                        state.viewport_height = viewport_height;
                    }
                    session.abr_mut().set_max_fps(cap);
                    ctrl_tx.send_modify(|c| {
                        c.scaling_mode = state.scaling_mode;
                        c.viewport_width = state.viewport_width;
                        c.viewport_height = state.viewport_height;
                        c.max_fps = cap;
                        c.current_fps = session.abr().current_fps();
                    });
                    info!(
                        session_id,
                        viewport_w = state.viewport_width,
                        viewport_h = state.viewport_height,
                        scaling_mode = ?state.scaling_mode,
                        max_fps = cap,
                        "updated host viewport / scaling mode per viewer request"
                    );
                }
                SessionEvent::DisplayConfig(DisplayConfigMsg::SelectDisplay { display_id }) => {
                    let (resolved_id, list_msg) = build_display_list_msg(display_id);
                    if resolved_id != state.active_display_id {
                        state.active_display_id = resolved_id;
                        state.idr_generation = state.idr_generation.wrapping_add(1);
                        ctrl_tx.send_modify(|c| {
                            c.display_id = resolved_id;
                            c.idr_generation = state.idr_generation;
                        });
                        info!(session_id, display_id = resolved_id, "switched active host display per viewer request");
                    }
                    let _ = session.send_display_config(&list_msg, now_ms);
                }
                SessionEvent::DisplayConfig(DisplayConfigMsg::RequestChroma { chroma: requested }) => {
                    // Only formats this host can really encode (VideoToolbox has no 4:4:4 HEVC).
                    let chroma = chroma_flags::clamp(requested, host_caps.chromas);
                    if chroma != requested {
                        warn!(session_id, ?requested, ?chroma, "requested chroma not supported by this host; using fallback");
                    }
                    state.negotiated_chroma = chroma;
                    state.idr_generation = state.idr_generation.wrapping_add(1);
                    ctrl_tx.send_modify(|c| {
                        c.chroma = chroma;
                        c.idr_generation = state.idr_generation;
                    });
                    info!(session_id, ?chroma, "updated host target chroma format per viewer request");
                }
                SessionEvent::MtuUpdated(mtu) => {
                    info!(session_id, mtu, "PMTUD upgraded host video MTU");
                }
                _ => {}
            }
        }
    }
}

/// Sends everything the pacer allows right now; returns when to come back for queued media.
async fn flush_outbound(
    sock: &BatchSocket,
    peer_addr: SocketAddr,
    session: &mut VeloSession,
    pacer: &mut Pacer,
    start: &Instant,
) -> Option<tokio::time::Instant> {
    let now = start.elapsed();
    let fps = session.abr().current_fps().max(1) as u64;
    let frame_interval = Duration::from_micros(1_000_000 / fps);
    let batch = session
        .drain_outbound_paced(
            pacer,
            frame_interval,
            now.as_millis() as u64,
            now.as_micros() as u64,
        )
        .unwrap_or_default();
    if !batch.is_empty() {
        let datagrams: Vec<Bytes> = batch.into_iter().map(|(_, d)| d).collect();
        if let Err(e) = sock.send_all(peer_addr, &datagrams).await {
            tracing::debug!(error = %e, "UDP send failed");
        }
    }
    session.has_queued_media().then(|| {
        tokio::time::Instant::now() + pacer.time_until_ready().max(Duration::from_micros(200))
    })
}

fn preferred_capture_format(chroma: ChromaFormat) -> PixelFormat {
    #[cfg(target_os = "macos")]
    {
        match chroma {
            ChromaFormat::Yuv420P10 => PixelFormat::P010,
            // Feed full-chroma BGRA8 into VideoToolbox for 4:2:2 10-bit so horizontal chroma is preserved!
            ChromaFormat::Yuv444 | ChromaFormat::Yuv422P10 => PixelFormat::Bgra8,
            ChromaFormat::Yuv420 => PixelFormat::Nv12,
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = chroma;
        PixelFormat::Nv12
    }
}

/// Computes the final GPU encode target dimensions from native monitor pixels, viewer viewport
/// (`FitViewport` vs `Native`), and closed-loop DRS scale. Never upscales past native resolution.
fn compute_encode_target_size(
    native_w: u16,
    native_h: u16,
    scaling_mode: ScalingMode,
    viewport_w: u16,
    viewport_h: u16,
    drs_scale_pct: u8,
) -> (u16, u16) {
    if native_w == 0 || native_h == 0 {
        return (native_w, native_h);
    }
    let nat_w = (native_w & !1).max(16);
    let nat_h = (native_h & !1).max(16);
    let (base_w, base_h) = if scaling_mode == ScalingMode::FitViewport
        && viewport_w >= 320
        && viewport_h >= 240
        && (nat_w > viewport_w || nat_h > viewport_h)
    {
        let sx = (viewport_w as f64) / (nat_w as f64);
        let sy = (viewport_h as f64) / (nat_h as f64);
        let s = sx.min(sy).min(1.0);
        let w = (((nat_w as f64) * s).round() as u16) & !1;
        let h = (((nat_h as f64) * s).round() as u16) & !1;
        (w.clamp(640.min(nat_w), nat_w), h.clamp(360.min(nat_h), nat_h))
    } else {
        (nat_w, nat_h)
    };
    if drs_scale_pct < 100 {
        let w = ((((base_w as u32) * (drs_scale_pct as u32) / 100) as u16) & !1)
            .clamp(640.min(base_w), base_w);
        let h = ((((base_h as u32) * (drs_scale_pct as u32) / 100) as u16) & !1)
            .clamp(360.min(base_h), base_h);
        (w.max(16), h.max(16))
    } else {
        (base_w.max(16), base_h.max(16))
    }
}

/// Dedicated OS thread for event-driven screen capture + hardware video encoding (up to 120fps).
/// Never runs on Tokio async workers so capture/encode stalls cannot jitter P0 input or NACKs.
fn run_capture_encode_worker(
    session_id: u32,
    use_synthetic_fallback: bool,
    ctrl_rx: watch::Receiver<EncodeControl>,
    encoded_tx: mpsc::Sender<WorkerMsg>,
    encoder_ltr: Arc<AtomicBool>,
    ltr_supported: Arc<AtomicBool>,
) {
    let initial = *ctrl_rx.borrow();
    let mut active_display_id = initial.display_id;
    let mut active_cap_fmt = preferred_capture_format(initial.chroma);
    let mut active_full_range = initial.full_range;
    let mut active_output_size: (u16, u16) = (0, 0);
    let mut native_w: u16 = 0;
    let mut native_h: u16 = 0;

    let cap_cfg = CaptureConfig {
        display_id: active_display_id,
        target_fps: initial.max_fps,
        include_cursor: false,
        preferred_format: active_cap_fmt,
        max_width: 0,
        max_height: 0,
        full_range: active_full_range,
    };

    let mut capturer: Box<dyn ScreenCapturer> = match start_native_capturer(cap_cfg) {
        Ok(c) => {
            info!(
                session_id,
                display_id = active_display_id,
                target_fps = cap_cfg.target_fps,
                "native screen capturer started on worker thread"
            );
            c
        }
        Err(e) if use_synthetic_fallback => {
            warn!(error = %e, "native capture unavailable; falling back to synthetic test stream");
            Box::new(SyntheticCapturer::new(1280, 720))
        }
        Err(e) => {
            error!(session_id, error = %e, "native screen capturer failed to start");
            return;
        }
    };

    let mut encoder: Option<ActiveEncoder> = None;
    let mut ltr_book = LtrBook::new();
    let mut acked_ltr_id: u16 = 0;
    let mut seen_ltr_refresh_gen: u64 = initial.ltr_refresh_generation;
    let mut last_captured: Option<velodesk_capture::CapturedFrame> = None;
    let mut last_captured_at = Instant::now();
    let mut captured_frame_fresh = false;
    let mut has_pending_dirty = false;
    let mut pending_dirty_ratio = 0.0f32;
    let mut logged_first_capture = false;
    let mut seen_idr_gen: u64 = 0;
    let mut last_encode_at = Instant::now() - Duration::from_secs(1);
    let mut last_encode_err: Option<Instant> = None;
    let mut last_idr_at: Option<Instant> = None;
    let mut last_dirty_at = Instant::now();
    let mut refinement_pending = false;
    let mut last_bitrate = initial.target_bps;

    loop {
        let ctrl = *ctrl_rx.borrow();
        if ctrl.shutdown || encoded_tx.is_closed() {
            break;
        }

        // Reinitialize capturer cleanly on live multi-display, chroma, or full-range switch.
        let want_cap_fmt = preferred_capture_format(ctrl.chroma);
        let need_cap_range_reinit = cfg!(target_os = "macos") && ctrl.full_range != active_full_range;
        if ctrl.display_id != active_display_id
            || want_cap_fmt != active_cap_fmt
            || need_cap_range_reinit
        {
            let new_cfg = CaptureConfig {
                display_id: ctrl.display_id,
                target_fps: ctrl.max_fps,
                include_cursor: false,
                preferred_format: want_cap_fmt,
                max_width: 0,
                max_height: 0,
                full_range: ctrl.full_range,
            };
            match start_native_capturer(new_cfg) {
                Ok(new_cap) => {
                    info!(
                        session_id,
                        display_id = ctrl.display_id,
                        format = ?want_cap_fmt,
                        full_range = ctrl.full_range,
                        "reinitialized screen capturer for display/chroma/range switch"
                    );
                    capturer = new_cap;
                    active_display_id = ctrl.display_id;
                    active_cap_fmt = want_cap_fmt;
                    active_full_range = ctrl.full_range;
                    active_output_size = (0, 0);
                    native_w = 0;
                    native_h = 0;
                    encoder = None;
                    last_captured = None;
                    seen_idr_gen = 0;
                }
                Err(e) => {
                    warn!(session_id, error = %e, "capturer reinit failed; keeping current capturer");
                    active_display_id = ctrl.display_id;
                    active_cap_fmt = want_cap_fmt;
                    active_full_range = ctrl.full_range;
                }
            }
        }

        // Event-driven capture wait. A dirty frame that is only waiting for the frame interval is
        // encoded when the interval elapses; a recent encoder drop/error backs off briefly so a
        // pending resync never busy-spins at 100% CPU.
        const ENCODE_ERR_BACKOFF: Duration = Duration::from_millis(5);
        let err_backoff = last_encode_err
            .and_then(|t| ENCODE_ERR_BACKOFF.checked_sub(t.elapsed()))
            .filter(|d| !d.is_zero());
        let wait = capture_wait(
            last_captured.is_some(),
            ctrl.idr_generation != seen_idr_gen
                || ctrl.ltr_refresh_generation != seen_ltr_refresh_gen,
            has_pending_dirty.then(|| frame_interval(&ctrl, pending_dirty_ratio)),
            last_encode_at.elapsed(),
            err_backoff,
        );
        let captured = match capturer.next_frame(wait) {
            Ok(opt) => opt,
            Err(CaptureError::DesktopSwitched) => {
                info!(session_id, "active desktop switched (lock screen <-> desktop); reinitializing capturer");
                if let Ok(new_cap) = start_native_capturer(CaptureConfig {
                    display_id: active_display_id,
                    target_fps: ctrl.max_fps,
                    preferred_format: active_cap_fmt,
                    full_range: active_full_range,
                    ..CaptureConfig::default()
                }) {
                    capturer = new_cap;
                    active_output_size = (0, 0);
                    native_w = 0;
                    native_h = 0;
                    encoder = None; // Re-bind zero-copy GPU encoder to fresh D3D11/IOSurface context
                    seen_idr_gen = 0;
                }
                None
            }
            Err(_) => None,
        };

        if let Some(mut f) = captured {
            if let Some(cursor) = f.cursor.take() {
                let _ = encoded_tx.try_send(WorkerMsg::Cursor(cursor));
            }
            if native_w == 0 || native_h == 0 {
                native_w = f.width;
                native_h = f.height;
            }
            if !logged_first_capture {
                logged_first_capture = true;
                info!(
                    session_id,
                    width = f.width,
                    height = f.height,
                    stride = f.stride,
                    format = ?f.format,
                    gpu_zero_copy = f.surface.is_gpu_zero_copy(),
                    "captured first desktop frame"
                );
            }
            pending_dirty_ratio = pending_dirty_ratio.max(f.dirty_area_ratio());
            has_pending_dirty = true;
            last_dirty_at = Instant::now();
            refinement_pending = true;
            last_captured = Some(f);
            last_captured_at = Instant::now();
            captured_frame_fresh = true;
            last_encode_err = None;
        }

        // Apply FitViewport + closed-loop DRS target size (macOS via SCK GPU resize; Windows via D3D11 VP).
        let desired_target = if native_w > 0 && native_h > 0 {
            compute_encode_target_size(
                native_w,
                native_h,
                ctrl.scaling_mode,
                ctrl.viewport_width,
                ctrl.viewport_height,
                ctrl.drs_scale_pct,
            )
        } else {
            (0, 0)
        };
        if desired_target.0 > 0 && desired_target != active_output_size {
            let _ = capturer.update_output(desired_target.0, desired_target.1, ctrl.max_fps);
            active_output_size = desired_target;
        }

        let Some(frame) = last_captured.as_ref() else {
            continue;
        };

        let force_idr = ctrl.idr_generation != seen_idr_gen;
        let want_ltr_refresh = ctrl.ltr_refresh_generation != seen_ltr_refresh_gen;
        if last_encode_err.is_some_and(|t| t.elapsed() < ENCODE_ERR_BACKOFF) {
            continue;
        }
        let mut is_refinement = false;
        let mut encode_bps = ctrl.target_bps;
        let should_encode = if force_idr || want_ltr_refresh {
            true
        } else if has_pending_dirty {
            last_encode_at.elapsed() >= frame_interval(&ctrl, pending_dirty_ratio)
        } else if refinement_pending
            && last_dirty_at.elapsed() >= Duration::from_millis(ctrl.refinement_delay_ms)
        {
            // Emit ONE sharp high-bitrate P-frame refinement (never a giant 500KB forced IDR!), then 0 kbps silence.
            refinement_pending = false;
            is_refinement = true;
            let min_refine = if frame.width >= 3200 {
                16_000_000.0
            } else {
                6_000_000.0
            };
            encode_bps = (((ctrl.target_bps as f64) * 1.8).max(min_refine) as u32).min(ctrl.max_bps);
            true
        } else {
            false
        };

        if !should_encode {
            continue;
        }

        // macOS SCK outputs already-FitViewport/DRS-scaled frames; Windows DXGI captures native
        // frames and D3D11VideoPreprocessor scales to (enc_target_w, enc_target_h) in VRAM (<0.3ms).
        #[cfg(target_os = "macos")]
        let (enc_target_w, enc_target_h) = (frame.width, frame.height);
        #[cfg(not(target_os = "macos"))]
        let (enc_target_w, enc_target_h) = if desired_target.0 > 0 && desired_target.1 > 0 {
            desired_target
        } else {
            (frame.width, frame.height)
        };

        let want_slices = if enc_target_w >= 2560 && ctrl.codec != VideoCodec::Av1 {
            ctrl.slices_per_frame.clamp(1, 4)
        } else {
            1
        };

        let want_loss_resilient = ctrl.loss_resilient && ltr_supported.load(Ordering::Acquire);
        let need_recreate = encoder.as_ref().is_none_or(|a| {
            a.width != enc_target_w
                || a.height != enc_target_h
                || a.codec != ctrl.codec
                || a.chroma != ctrl.chroma
                || a.full_range != ctrl.full_range
                || a.slices != want_slices
                || a.loss_resilient != want_loss_resilient
        });
        let mut request_kf = force_idr;
        if need_recreate {
            match create_hardware_encoder_for_surface(
                EncoderConfig {
                    width: enc_target_w,
                    height: enc_target_h,
                    bitrate_bps: encode_bps,
                    fps: ctrl.max_fps,
                    codec: ctrl.codec,
                    chroma: ctrl.chroma,
                    slices_per_frame: want_slices,
                    loss_resilient: want_loss_resilient,
                    full_range: ctrl.full_range,
                },
                Some(&frame.surface),
            ) {
                Ok(enc) => {
                    let (enc_w, enc_h) = enc.output_size();
                    let supports_ltr = enc.supports_ltr();
                    if want_loss_resilient && !supports_ltr {
                        ltr_supported.store(false, Ordering::Release);
                    }
                    info!(
                        session_id,
                        codec = ?enc.codec(),
                        chroma = ?enc.chroma(),
                        full_range = ctrl.full_range,
                        slices = want_slices,
                        src_w = frame.width,
                        src_h = frame.height,
                        enc_w,
                        enc_h,
                        fps = ctrl.max_fps,
                        gpu_zero_copy = frame.surface.is_gpu_zero_copy(),
                        loss_resilient = want_loss_resilient && supports_ltr,
                        ltr = supports_ltr,
                        "video encoder ready"
                    );
                    encoder_ltr.store(supports_ltr, Ordering::Release);
                    encoder = Some(ActiveEncoder {
                        width: enc_target_w,
                        height: enc_target_h,
                        codec: ctrl.codec,
                        chroma: ctrl.chroma,
                        full_range: ctrl.full_range,
                        slices: want_slices,
                        loss_resilient: want_loss_resilient && supports_ltr,
                        enc,
                    });
                    // A new encoder has no references: start with an IDR, forget old LTRs.
                    ltr_book.clear();
                    acked_ltr_id = 0;
                    request_kf = true;
                    last_bitrate = encode_bps;
                }
                Err(e) => {
                    error!(
                        session_id,
                        width = enc_target_w,
                        height = enc_target_h,
                        error = %e,
                        "video encoder creation failed"
                    );
                    break;
                }
            }
        }

        if let Some(ActiveEncoder { enc, .. }) = &mut encoder {
            if encode_bps.abs_diff(last_bitrate) > 250_000 {
                let _ = enc.set_bitrate(encode_bps);
                last_bitrate = encode_bps;
            }
            // Report viewer-confirmed LTRs: only acknowledged LTRs may be refreshed from.
            if ctrl.ltr_ack_id != acked_ltr_id {
                acked_ltr_id = ctrl.ltr_ack_id;
                if let Some(token) = ltr_book.token(acked_ltr_id) {
                    enc.acknowledge_ltr(token);
                }
            }
            let mut req = EncodeRequest {
                force_keyframe: request_kf,
                ltr_refresh: false,
                is_refinement,
            };
            if want_ltr_refresh && !request_kf {
                match ltr_book.token(ctrl.ltr_refresh_id) {
                    Some(token) if enc.supports_ltr() => {
                        // The viewer named this LTR in its request, so it certainly holds it.
                        enc.acknowledge_ltr(token);
                        req.ltr_refresh = true;
                    }
                    _ => {
                        // Stale LTR request right after an IDR already cleared `ltr_book`: honor
                        // the IDR throttle instead of firing a second back-to-back IDR.
                        if last_idr_at.is_some_and(|t| t.elapsed() < Duration::from_millis(350)) {
                            seen_ltr_refresh_gen = ctrl.ltr_refresh_generation;
                            if !has_pending_dirty && !is_refinement {
                                continue;
                            }
                        } else {
                            req.force_keyframe = true;
                        }
                    }
                }
            }
            // Stamp cadence start *before* encoding so slow encodes do not inflate the period
            // to `frame_interval + encode_time`.
            let encode_started = Instant::now();
            match enc.encode_surface_with(&frame.surface, frame.stride, req) {
                Ok(encoded) => {
                    last_encode_at = encode_started;
                    last_encode_err = None;
                    has_pending_dirty = false;
                    pending_dirty_ratio = 0.0;
                    let fresh_capture = std::mem::take(&mut captured_frame_fresh);
                    if encoded.is_keyframe {
                        last_idr_at = Some(encode_started);
                        seen_idr_gen = ctrl.idr_generation;
                        seen_ltr_refresh_gen = ctrl.ltr_refresh_generation;
                        // An IDR flushes every reference: earlier LTRs are gone on both sides.
                        ltr_book.clear();
                    } else if encoded.ltr_refresh || want_ltr_refresh {
                        seen_ltr_refresh_gen = ctrl.ltr_refresh_generation;
                    }
                    let ltr_mark_id = encoded.ltr_token.map_or(0, |t| ltr_book.assign(t));
                    let (enc_w, enc_h) = enc.output_size();
                    let msg = EncodedFrameMsg {
                        native_width: if native_w > 0 { native_w } else { enc_w },
                        native_height: if native_h > 0 { native_h } else { enc_h },
                        width: enc_w,
                        height: enc_h,
                        codec: encoded.codec,
                        chroma: enc.chroma(),
                        full_range: ctrl.full_range,
                        is_keyframe: encoded.is_keyframe,
                        is_refinement,
                        ltr_mark_id,
                        ltr_refresh: encoded.ltr_refresh,
                        ltr_ref_id: ctrl.ltr_refresh_id,
                        captured_at: (!is_refinement && fresh_capture).then_some(last_captured_at),
                        dirty_rects: frame.dirty_rects.clone(),
                        bitstream: encoded.bitstream,
                    };
                    // Never drop an encoded frame here: every later P-frame references it, and the
                    // viewer could not even detect the gap (frame IDs are assigned at send time).
                    // Blocking applies back-pressure to capture/encode instead.
                    if encoded_tx.blocking_send(WorkerMsg::Video(msg)).is_err() {
                        break;
                    }
                }
                Err(e) => {
                    // Low-latency rate control may drop a frame to hold the bitrate; back off
                    // briefly so pending IDR/LTR requests never busy-spin the encode thread.
                    last_encode_err = Some(Instant::now());
                    tracing::debug!(session_id, error = %e, "encoder produced no frame");
                }
            }
        }
    }
}

/// Encoder bound to the current capture geometry and settings.
struct ActiveEncoder {
    width: u16,
    height: u16,
    codec: VideoCodec,
    chroma: ChromaFormat,
    full_range: bool,
    slices: u8,
    loss_resilient: bool,
    enc: Box<dyn VideoEncoder>,
}

/// How long the worker may block waiting for the next captured frame. A dirty frame that is only
/// held back by the frame interval must be encoded the moment the interval elapses, not after
/// the next capture event (up to a whole frame later).
fn capture_wait(
    have_frame: bool,
    resync_pending: bool,
    pending_interval: Option<Duration>,
    since_last_encode: Duration,
    encode_err_backoff: Option<Duration>,
) -> Duration {
    const IDLE_POLL: Duration = Duration::from_millis(4);
    if !have_frame {
        Duration::from_millis(25)
    } else if let Some(backoff) = encode_err_backoff {
        backoff.min(IDLE_POLL)
    } else if resync_pending {
        Duration::ZERO
    } else if let Some(interval) = pending_interval {
        interval.saturating_sub(since_last_encode).min(IDLE_POLL)
    } else {
        IDLE_POLL
    }
}

/// Minimum spacing between encoded frames: on high-bandwidth direct P2P/LAN links, keep full
/// 60/120fps responsiveness for typing, sidebars, and small window drags (only resting at 30fps
/// for sub-0.2% cursor-blink ticks); on Relay or low-bandwidth links, cap small edits (<3%) at 30fps.
fn frame_interval(ctrl: &EncodeControl, dirty_ratio: f32) -> Duration {
    let high_bw_direct = !ctrl.is_relay && ctrl.target_bps >= 10_000_000;
    let small_dirty_thresh = if high_bw_direct { 0.002 } else { 0.03 };
    let fps = if dirty_ratio < small_dirty_thresh {
        ctrl.current_fps.min(30)
    } else {
        ctrl.current_fps
    }
    .max(10);
    Duration::from_micros(1_000_000 / fps as u64)
}

async fn send_ws<S>(sink: &mut S, msg: &SignalingMessage) -> Result<(), ()>
where
    S: SinkExt<Message> + Unpin,
{
    let json = serde_json::to_string(msg).map_err(|_| ())?;
    sink.send(Message::Text(json.into())).await.map_err(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_dirty_frame_is_encoded_when_its_interval_elapses() {
        let interval = Duration::from_micros(8_333); // 120fps
        // 7ms after the last encode: wait only the remaining ~1.3ms, not a full poll period.
        let w = capture_wait(true, false, Some(interval), Duration::from_millis(7), None);
        assert!(w <= Duration::from_micros(1_400) && w >= Duration::from_micros(1_200), "{w:?}");
        // Interval already passed: encode now.
        assert_eq!(
            capture_wait(true, false, Some(interval), Duration::from_millis(9), None),
            Duration::ZERO
        );
        // A resync request (IDR / LTR refresh) never waits when the encoder is healthy...
        assert_eq!(capture_wait(true, true, None, Duration::ZERO, None), Duration::ZERO);
        // ...but backs off briefly after an encoder drop/error instead of busy-spinning.
        assert_eq!(
            capture_wait(
                true,
                true,
                None,
                Duration::ZERO,
                Some(Duration::from_millis(3))
            ),
            Duration::from_millis(3)
        );
        // Nothing pending: poll for new captures.
        assert_eq!(capture_wait(true, false, None, Duration::ZERO, None), Duration::from_millis(4));
        assert_eq!(capture_wait(false, false, None, Duration::ZERO, None), Duration::from_millis(25));
    }

    #[test]
    fn fit_viewport_computes_exact_aspect_preserving_dimensions_without_upscaling() {
        // 5K host -> 1080p viewer window in FitViewport: exact 1:1 physical match
        assert_eq!(
            compute_encode_target_size(5120, 2880, ScalingMode::FitViewport, 1920, 1080, 100),
            (1920, 1080)
        );
        // 4K 16:9 host -> 2880x1800 16:10 Retina viewer: preserves 16:9 aspect -> 2880x1620
        assert_eq!(
            compute_encode_target_size(3840, 2160, ScalingMode::FitViewport, 2880, 1800, 100),
            (2880, 1620)
        );
        // 1080p host -> 4K viewer: never upscales above native!
        assert_eq!(
            compute_encode_target_size(1920, 1080, ScalingMode::FitViewport, 3840, 2160, 100),
            (1920, 1080)
        );
        // Native mode ignores viewport, still honors DRS scale
        assert_eq!(
            compute_encode_target_size(3840, 2160, ScalingMode::Native, 1920, 1080, 100),
            (3840, 2160)
        );
        assert_eq!(
            compute_encode_target_size(3840, 2160, ScalingMode::Native, 1920, 1080, 50),
            (1920, 1080)
        );
        // FitViewport + DRS stacks cleanly and aligns to 2px
        assert_eq!(
            compute_encode_target_size(3840, 2160, ScalingMode::FitViewport, 2560, 1440, 75),
            (1920, 1080)
        );
    }

    #[test]
    fn high_bandwidth_direct_runs_small_edits_at_full_fps_while_relay_saves_bits() {
        let mut ctrl = EncodeControl {
            codec: VideoCodec::H265,
            chroma: ChromaFormat::Yuv420,
            full_range: true,
            is_relay: false,
            display_id: 0,
            scaling_mode: ScalingMode::FitViewport,
            viewport_width: 1920,
            viewport_height: 1080,
            drs_scale_pct: 100,
            slices_per_frame: 1,
            target_bps: 30_000_000,
            max_bps: 100_000_000,
            current_fps: 120,
            max_fps: 120,
            refinement_delay_ms: 180,
            idr_generation: 1,
            loss_resilient: false,
            ltr_ack_id: 0,
            ltr_refresh_generation: 0,
            ltr_refresh_id: 0,
            shutdown: false,
        };
        // 1% dirty area (typing / sidebar scroll) on 30 Mbps direct LAN -> full 120fps (~8.3ms)
        assert_eq!(frame_interval(&ctrl, 0.01), Duration::from_micros(1_000_000 / 120));
        // Tiny 0.1% cursor blink -> rests at 30fps
        assert_eq!(frame_interval(&ctrl, 0.001), Duration::from_micros(1_000_000 / 30));
        // Same 1% dirty area over Relay -> caps at 30fps to save relay bandwidth
        ctrl.is_relay = true;
        assert_eq!(frame_interval(&ctrl, 0.01), Duration::from_micros(1_000_000 / 30));
    }
}
