mod latency;
mod mailbox;

pub use latency::{LatencySample, LatencyStats, LatencySummary};

pub use mailbox::{mailbox, MailboxReceiver, MailboxSender};

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;
use tracing::{info, warn};
#[cfg(target_os = "windows")]
use velodesk_codec::create_hardware_decoder;
use velodesk_codec::{
    create_hardware_decoder_for_device, DecodedFrame, DecoderDeviceTarget, VideoDecoder,
};
use velodesk_input::keymap::mods;
use velodesk_input::{ClipboardSync, CrossOsMapper, PlatformOs};
use velodesk_protocol::{
    chroma_flags, codec_flags, feature_flags, AuthChallenge, CandidateKind, ChromaFormat,
    ClipboardPayload, CursorUpdate, DeviceId, DisplayConfigMsg, DisplayDescriptor, HandshakeResp,
    IceCandidate, InputEvent, MsgType, PacketFlags, PacketHeader, PasswordVerifier,
    RelayBindPacket, RelayToken, ScalingMode, SessionCapabilities, SignalingMessage, VideoCodec,
    VideoFramePayload, ViewerHandshake, WirePacket, LAN_UDP_PACKET_LEN,
};
use velodesk_transport::{
    bind_tuned_udp_socket, discover_local_lan_candidates, race_udp_hole_punch,
    stun_discover_reflexive, AbrConfig, BatchSocket, RecvBatch, SessionEvent, VeloSession,
    DEFAULT_UDP_SOCKET_BUF_BYTES,
};

#[derive(Debug, Error)]
pub enum ViewerError {
    #[error("signaling failed: {0}")]
    Signaling(String),

    #[error("remote host rejected password")]
    WrongPassword,

    #[error("transport error: {0}")]
    Transport(String),

    #[error("codec error: {0}")]
    Codec(String),
}

pub type Result<T> = std::result::Result<T, ViewerError>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectParams {
    pub signaling_url: String,
    pub stun_server: SocketAddr,
    pub target_device_id: DeviceId,
    pub password: String,
}

/// Real-time telemetry pushed to the desktop HUD floating bar.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveTelemetry {
    pub connected: bool,
    pub route: String, // "LAN P2P" / "IPv4 P2P" / "Relay"
    pub codec: String, // "H.265" / "H.264" / "AV1"
    pub chroma: String, // "4:2:0" / "10-bit" / "4:4:4"
    pub width: u16,
    pub height: u16,
    pub rtt_ms: u16,
    pub fps: f32,
    pub bitrate_mbps: f32,
    pub fec_recovered_frames: u64,
    pub dropped_frames: u64,
    /// Estimated capture-to-decoded latency (host + RTT/2 + receive + decode), p50 / p99.
    pub latency_p50_ms: f32,
    pub latency_p99_ms: f32,
    pub latency_host_ms: f32,
    pub latency_network_ms: f32,
    pub latency_decode_ms: f32,
}

impl Default for LiveTelemetry {
    fn default() -> Self {
        Self {
            connected: false,
            route: "Connecting".into(),
            codec: "-".into(),
            chroma: "4:2:0".into(),
            width: 0,
            height: 0,
            rtt_ms: 0,
            fps: 0.0,
            bitrate_mbps: 0.0,
            fec_recovered_frames: 0,
            dropped_frames: 0,
            latency_p50_ms: 0.0,
            latency_p99_ms: 0.0,
            latency_host_ms: 0.0,
            latency_network_ms: 0.0,
            latency_decode_ms: 0.0,
        }
    }
}

/// Active multi-display inventory reported by the remote Host.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RemoteDisplayState {
    pub active_display_id: u32,
    pub displays: Vec<DisplayDescriptor>,
}

pub struct ViewerHandle {
    pub input_tx: mpsc::UnboundedSender<InputEvent>,
    pub clipboard_nudge_tx: mpsc::UnboundedSender<()>,
    display_cmd_tx: mpsc::UnboundedSender<DisplayConfigMsg>,
    frame_rx: Option<MailboxReceiver<DecodedFrame>>,
    cursor_rx: Option<mpsc::Receiver<CursorUpdate>>,
    pub telemetry_rx: watch::Receiver<LiveTelemetry>,
    pub displays_rx: watch::Receiver<RemoteDisplayState>,
    shutdown_tx: watch::Sender<bool>,
}

impl ViewerHandle {
    /// Decoded frames for presentation. Only the newest frame is kept: a slow presenter skips
    /// stale frames instead of queueing latency.
    pub fn take_frame_rx(&mut self) -> Option<MailboxReceiver<DecodedFrame>> {
        self.frame_rx.take()
    }

    pub fn take_cursor_rx(&mut self) -> Option<mpsc::Receiver<CursorUpdate>> {
        self.cursor_rx.take()
    }

    pub fn sync_clipboard_now(&self) {
        let _ = self.clipboard_nudge_tx.send(());
    }

    pub fn select_display(&self, display_id: u32) {
        let _ = self
            .display_cmd_tx
            .send(DisplayConfigMsg::SelectDisplay { display_id });
    }

    pub fn request_chroma(&self, chroma: ChromaFormat) {
        let _ = self
            .display_cmd_tx
            .send(DisplayConfigMsg::RequestChroma { chroma });
    }

    pub fn update_viewport(
        &self,
        viewport_width: u16,
        viewport_height: u16,
        scale_factor_x100: u16,
        scaling_mode: ScalingMode,
        max_fps: u8,
    ) {
        let _ = self.display_cmd_tx.send(DisplayConfigMsg::ViewportUpdate {
            viewport_width,
            viewport_height,
            scale_factor_x100,
            scaling_mode,
            max_fps,
        });
    }

    pub fn disconnect(&self) {
        let _ = self.shutdown_tx.send(true);
    }
}

struct DecodeTelemetryAtomic {
    decoded_frames: AtomicU32,
    width: AtomicU32,
    height: AtomicU32,
    codec_wire: AtomicU8,
    chroma_wire: AtomicU8,
}

impl Default for DecodeTelemetryAtomic {
    fn default() -> Self {
        Self {
            decoded_frames: AtomicU32::new(0),
            width: AtomicU32::new(0),
            height: AtomicU32::new(0),
            codec_wire: AtomicU8::new(0),
            chroma_wire: AtomicU8::new(ChromaFormat::Yuv420 as u8),
        }
    }
}

fn probe_local_hevc_decode() -> bool {
    static CAN_HEVC: OnceLock<bool> = OnceLock::new();
    *CAN_HEVC.get_or_init(|| {
        #[cfg(target_os = "macos")]
        {
            true
        }
        #[cfg(target_os = "windows")]
        {
            create_hardware_decoder(VideoCodec::H265, 1920, 1080).is_ok()
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            false
        }
    })
}

fn probe_local_av1_decode() -> bool {
    static CAN_AV1: OnceLock<bool> = OnceLock::new();
    *CAN_AV1.get_or_init(|| {
        #[cfg(target_os = "windows")]
        {
            create_hardware_decoder(VideoCodec::Av1, 1920, 1080).is_ok()
        }
        #[cfg(not(target_os = "windows"))]
        {
            false
        }
    })
}

fn local_viewer_capabilities() -> SessionCapabilities {
    let mut codecs = codec_flags::H264;
    if probe_local_hevc_decode() {
        codecs |= codec_flags::H265;
    }
    if probe_local_av1_decode() {
        codecs |= codec_flags::AV1;
    }
    #[cfg(target_os = "macos")]
    let chromas = chroma_flags::YUV420_8
        | chroma_flags::YUV420_10
        | chroma_flags::YUV444_8
        | chroma_flags::YUV422_10;
    #[cfg(not(target_os = "macos"))]
    let chromas = chroma_flags::YUV420_8 | chroma_flags::YUV420_10 | chroma_flags::YUV444_8;

    SessionCapabilities {
        codecs,
        chromas,
        features: feature_flags::STRIPED_FEC
            | feature_flags::DYNAMIC_RESOLUTION
            | feature_flags::HARDWARE_CURSOR
            | feature_flags::LTR_RECOVERY
            | feature_flags::SLICE_STREAMING
            | feature_flags::FULL_RANGE_COLOR,
        max_width: 5120,
        max_height: 2880,
        max_fps: 120,
        viewport_width: 0,
        viewport_height: 0,
        scale_factor_x100: 100,
        scaling_mode: ScalingMode::FitViewport,
        platform_os: PlatformOs::current().to_wire_byte(),
    }
}

/// Establishes an end-to-end encrypted, UDP-first VeloDesk viewer session (CPU pixel output).
/// Decoder bound to the stream parameters it was created for: (codec, chroma, width, height).
type ActiveDecoder = (VideoCodec, ChromaFormat, u16, u16, Box<dyn VideoDecoder>);

/// One compressed frame queued for the decoder thread.
struct DecodeJob {
    is_keyframe: bool,
    full_range: bool,
    frame: VideoFramePayload,
    /// First packet -> decodable (transport).
    receive_ms: u32,
    queued_at: Instant,
}

/// Capacity of the network -> decoder queue. Large enough to absorb the burst of held frames
/// released at once when a NACK retransmit fills a gap (~250ms at 120fps); hardware decoders
/// drain such a burst far faster than real time.
const DECODE_QUEUE_DEPTH: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FeedResult {
    Sent,
    /// Dropped on purpose: waiting for a keyframe after an earlier overflow.
    Skipped,
    /// Queue full: this frame was dropped, so a keyframe must be requested.
    Overflow,
}

/// Network-side handoff to the decoder thread. A compressed frame is never dropped silently:
/// once one is dropped, every following frame is held back until a keyframe restarts the chain.
struct DecodeFeed {
    tx: SyncSender<DecodeJob>,
    waiting_for_keyframe: bool,
}

impl DecodeFeed {
    fn new(tx: SyncSender<DecodeJob>) -> Self {
        Self {
            tx,
            waiting_for_keyframe: false,
        }
    }

    fn push(
        &mut self,
        is_keyframe: bool,
        full_range: bool,
        frame: VideoFramePayload,
        receive_ms: u32,
    ) -> FeedResult {
        if self.waiting_for_keyframe && !is_keyframe {
            return FeedResult::Skipped;
        }
        match self.tx.try_send(DecodeJob {
            is_keyframe,
            full_range,
            frame,
            receive_ms,
            queued_at: Instant::now(),
        }) {
            Ok(()) => {
                if is_keyframe {
                    self.waiting_for_keyframe = false;
                }
                FeedResult::Sent
            }
            Err(TrySendError::Full(_)) => {
                self.waiting_for_keyframe = true;
                FeedResult::Overflow
            }
            Err(TrySendError::Disconnected(_)) => FeedResult::Skipped,
        }
    }
}

/// Decoder-thread gate: after a decode error (or a fresh decoder) only a keyframe may be decoded,
/// otherwise the decoder would run on missing references and show corrupted output.
struct DecoderGate {
    waiting_for_keyframe: bool,
}

impl DecoderGate {
    fn new() -> Self {
        Self {
            waiting_for_keyframe: true,
        }
    }

    fn admit(&mut self, is_keyframe: bool) -> bool {
        if is_keyframe {
            self.waiting_for_keyframe = false;
            true
        } else {
            !self.waiting_for_keyframe
        }
    }

    fn on_decode_error(&mut self) {
        self.waiting_for_keyframe = true;
    }

    fn on_decoder_recreated(&mut self) {
        self.waiting_for_keyframe = true;
    }
}

pub async fn connect_viewer(params: ConnectParams) -> Result<ViewerHandle> {
    connect_viewer_with_device(params, DecoderDeviceTarget::default(), false).await
}

/// Establishes an end-to-end encrypted VeloDesk viewer session with optional zero-copy GPU
/// hardware decoding bound directly to the native Metal / DirectComposition renderer device.
pub async fn connect_viewer_with_device(
    params: ConnectParams,
    decoder_device: DecoderDeviceTarget,
    zero_copy_gpu: bool,
) -> Result<ViewerHandle> {
    let socket = Arc::new(
        bind_tuned_udp_socket(
            "0.0.0.0:0".parse().unwrap(),
            DEFAULT_UDP_SOCKET_BUF_BYTES,
        )
        .map_err(|e| ViewerError::Transport(e.to_string()))?,
    );
    let local_port = socket.local_addr().map(|a| a.port()).unwrap_or(0);

    // 1. Gather ALL physical LAN + VPN-mesh + STUN Reflexive IPv4 candidates on our reused UDP socket.
    let mut viewer_candidates = discover_local_lan_candidates(local_port);
    if let Ok(pub_addr) =
        stun_discover_reflexive(&socket, params.stun_server, Duration::from_millis(800)).await
    {
        viewer_candidates.push(IceCandidate {
            kind: CandidateKind::StunReflexive,
            addr: pub_addr,
            priority: 500,
        });
    }
    info!(
        viewer_candidates = ?viewer_candidates.iter().map(|c| c.addr).collect::<Vec<_>>(),
        "gathered viewer ICE candidates"
    );

    // 2. Contact Signaling server to locate target 9-digit DeviceId & exchange ICE candidates.
    let (ws, _) = tokio_tungstenite::connect_async(&params.signaling_url)
        .await
        .map_err(|e| ViewerError::Signaling(e.to_string()))?;
    let (mut ws_tx, mut ws_rx) = ws.split();

    let req = SignalingMessage::ConnectRequest {
        target_device_id: params.target_device_id,
        viewer_candidates,
    };
    let req_json = serde_json::to_string(&req).map_err(|e| ViewerError::Signaling(e.to_string()))?;
    ws_tx
        .send(Message::Text(req_json.into()))
        .await
        .map_err(|e| ViewerError::Signaling(e.to_string()))?;

    let (session_id, host_pubkey_hex, host_candidates, punch_key_hex, relay_addr, relay_token_hex) =
        loop {
            let msg = tokio::time::timeout(Duration::from_secs(6), ws_rx.next())
                .await
                .map_err(|_| ViewerError::Signaling("timed out waiting for remote host".into()))?
                .ok_or_else(|| ViewerError::Signaling("signaling closed".into()))?
                .map_err(|e| ViewerError::Signaling(e.to_string()))?;

            if let Message::Text(txt) = msg {
                if let Ok(parsed) = serde_json::from_str::<SignalingMessage>(&txt) {
                    match parsed {
                        SignalingMessage::SessionOffer {
                            session_id,
                            peer_public_key_hex,
                            peer_candidates,
                            punch_key_hex,
                            relay_addr,
                            relay_token_hex,
                        } => {
                            break (
                                session_id,
                                peer_public_key_hex,
                                peer_candidates,
                                punch_key_hex,
                                relay_addr,
                                relay_token_hex,
                            );
                        }
                        SignalingMessage::Error { message, .. } => {
                            return Err(ViewerError::Signaling(message));
                        }
                        _ => {}
                    }
                }
            }
        };

    // 3. Race IPv4 P2P UDP hole punch (1200ms budget) -> seamless Relay fallback!
    let punch_key: [u8; 32] = hex::decode(&punch_key_hex)
        .map_err(|e| ViewerError::Transport(e.to_string()))?
        .try_into()
        .map_err(|_| ViewerError::Transport("bad punch_key".into()))?;

    info!(
        session_id,
        host_candidates = ?host_candidates.iter().map(|c| c.addr).collect::<Vec<_>>(),
        "received host ICE candidates; starting UDP hole punch"
    );

    let route = race_udp_hole_punch(
        socket.clone(),
        session_id,
        punch_key,
        &host_candidates,
        Some(relay_addr),
        Duration::from_millis(1200),
    )
    .await
    .map_err(|e| ViewerError::Transport(e.to_string()))?;

    let mut peer_addr = route.peer_addr;
    let mut route_label = match route.kind {
        CandidateKind::Lan => "LAN P2P",
        CandidateKind::StunReflexive | CandidateKind::UpnpMapped => "IPv4 P2P",
        CandidateKind::Relay => "Relay",
    }
    .to_string();

    let token_bytes = hex::decode(&relay_token_hex)
        .map_err(|e| ViewerError::Transport(e.to_string()))?;
    let relay_token = RelayToken::from_bytes(&token_bytes)
        .map_err(|e| ViewerError::Transport(e.to_string()))?;
    let bind_bytes = RelayBindPacket {
        is_host: false,
        token: relay_token,
    }
    .encode();

    if route.kind == CandidateKind::Relay {
        socket
            .send_to(&bind_bytes, relay_addr)
            .await
            .map_err(|e| ViewerError::Transport(e.to_string()))?;
    }

    // 4. Perform 1-RTT E2EE v2 Handshake (verifies Host's Ed25519 identity pubkey & cipher).
    let host_pubkey: [u8; 32] = hex::decode(&host_pubkey_hex)
        .map_err(|e| ViewerError::Transport(e.to_string()))?
        .try_into()
        .map_err(|_| ViewerError::Transport("invalid host pubkey".into()))?;

    let (hs, init) = ViewerHandshake::start(session_id);
    let mut hs = Some(hs);
    let init_pkt = WirePacket::new(
        PacketHeader::new(MsgType::HandshakeInit, PacketFlags::NONE, session_id, 1, 0, 1, 0),
        init.encode(),
    );
    let init_wire = init_pkt
        .encode_plain()
        .map_err(|e| ViewerError::Transport(e.to_string()))?;

    let mut recv_buf = [0u8; 2048];
    let mut crypto = {
        let mut res = None;
        for attempt in 0..12 {
            if attempt == 4 && peer_addr != relay_addr {
                peer_addr = relay_addr;
                route_label = "Relay".into();
                let _ = socket.send_to(&bind_bytes, relay_addr).await;
            }
            if peer_addr == relay_addr {
                let _ = socket.send_to(&bind_bytes, relay_addr).await;
            }
            socket
                .send_to(&init_wire, peer_addr)
                .await
                .map_err(|e| ViewerError::Transport(e.to_string()))?;
            let step_deadline = Instant::now() + Duration::from_millis(350);
            while Instant::now() < step_deadline {
                let rem = step_deadline.saturating_duration_since(Instant::now());
                let Ok(Ok((n, src))) =
                    tokio::time::timeout(rem, socket.recv_from(&mut recv_buf)).await
                else {
                    break;
                };
                if let Ok(pkt) = WirePacket::decode_plain(&recv_buf[..n]) {
                    if pkt.header.msg_type == MsgType::HandshakeResp
                        && pkt.header.session_id == session_id
                    {
                        let resp = HandshakeResp::decode(&pkt.payload)
                            .map_err(|e| ViewerError::Transport(e.to_string()))?;
                        peer_addr = src;
                        if let Some(pending_hs) = hs.take() {
                            res = Some(
                                pending_hs
                                    .finish(&resp, &host_pubkey)
                                    .map_err(|e| ViewerError::Transport(e.to_string()))?,
                            );
                        }
                        break;
                    }
                }
            }
            if res.is_some() {
                break;
            }
        }
        res.ok_or_else(|| ViewerError::Transport("E2EE handshake timed out".into()))?
    };

    // 5. Encrypted zero-plaintext password proof!
    let challenge = loop {
        let (n, _) = tokio::time::timeout(Duration::from_secs(4), socket.recv_from(&mut recv_buf))
            .await
            .map_err(|_| ViewerError::Transport("auth challenge timed out".into()))?
            .map_err(|e| ViewerError::Transport(e.to_string()))?;
        if let Ok(pkt) = crypto.open(&recv_buf[..n]) {
            if pkt.header.msg_type == MsgType::AuthChallenge {
                break AuthChallenge::decode(&pkt.payload)
                    .map_err(|e| ViewerError::Transport(e.to_string()))?;
            }
        }
    };

    let proof = PasswordVerifier::compute_proof(
        crypto.auth_key(),
        &params.password,
        &challenge.password_salt,
        &challenge.challenge_nonce,
    );
    let mut proof_payload = Vec::with_capacity(33);
    proof_payload.extend_from_slice(&proof.encode());
    proof_payload.push(PlatformOs::current().to_wire_byte());
    let proof_pkt = WirePacket::new(
        PacketHeader::new(MsgType::AuthProof, PacketFlags::NONE, session_id, 2, 0, 1, 0),
        proof_payload,
    );
    let proof_wire = crypto
        .seal(&proof_pkt)
        .map_err(|e| ViewerError::Transport(e.to_string()))?;
    socket
        .send_to(&proof_wire, peer_addr)
        .await
        .map_err(|e| ViewerError::Transport(e.to_string()))?;

    let (authed, host_os) = loop {
        let (n, _) = tokio::time::timeout(Duration::from_secs(4), socket.recv_from(&mut recv_buf))
            .await
            .map_err(|_| ViewerError::Transport("auth result timed out".into()))?
            .map_err(|e| ViewerError::Transport(e.to_string()))?;
        if let Ok(pkt) = crypto.open(&recv_buf[..n]) {
            if pkt.header.msg_type == MsgType::AuthResult {
                let ok = pkt.payload.first().copied().unwrap_or(0) != 0;
                let os = pkt
                    .payload
                    .get(1)
                    .copied()
                    .and_then(PlatformOs::from_wire_byte)
                    .unwrap_or_else(PlatformOs::current);
                break (ok, os);
            }
        }
    };
    if !authed {
        return Err(ViewerError::WrongPassword);
    }

    let viewer_os = PlatformOs::current();
    let mapper = CrossOsMapper::new(viewer_os, host_os);
    let is_relay = peer_addr == relay_addr;
    let viewer_caps = local_viewer_capabilities();
    info!(
        session_id,
        route = %route_label,
        %peer_addr,
        cipher = ?crypto.cipher_suite(),
        codecs_mask = viewer_caps.codecs,
        ?viewer_os,
        ?host_os,
        "Viewer authenticated! starting decoupled network + hardware decode pipeline"
    );

    let (input_tx, mut input_rx) = mpsc::unbounded_channel::<InputEvent>();
    let (clipboard_nudge_tx, mut clipboard_nudge_rx) = mpsc::unbounded_channel::<()>();
    let (display_cmd_tx, mut display_cmd_rx) = mpsc::unbounded_channel::<DisplayConfigMsg>();
    let (frame_tx, frame_rx) = mailbox::<DecodedFrame>();
    let (cursor_tx, cursor_rx) = mpsc::channel::<CursorUpdate>(16);
    let (displays_tx, displays_rx) = watch::channel(RemoteDisplayState::default());
    let (telemetry_tx, telemetry_rx) = watch::channel(LiveTelemetry {
        connected: true,
        route: route_label.clone(),
        rtt_ms: route.rtt_ms,
        ..LiveTelemetry::default()
    });
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

    // Spawn dedicated OS decoder thread so hardware/software decode NEVER stalls UDP socket receive,
    // NACK generation, or P0 mouse/keyboard forwarding at 4K@60~120fps!
    let (dec_tx, dec_rx) = std::sync::mpsc::sync_channel::<DecodeJob>(DECODE_QUEUE_DEPTH);
    let dec_metrics = Arc::new(DecodeTelemetryAtomic::default());
    let dec_metrics_worker = dec_metrics.clone();
    // Raised by the decoder thread when it needs a keyframe (decode error / waiting after one).
    let need_keyframe = Arc::new(AtomicBool::new(false));
    let need_keyframe_worker = need_keyframe.clone();
    // Raised when this machine cannot decode the 4:4:4 stream it was sent: fall back to 4:2:0.
    let need_chroma_fallback = Arc::new(AtomicBool::new(false));
    let need_chroma_fallback_worker = need_chroma_fallback.clone();
    // Per-frame pipeline latency (filled by the decoder thread) and the RTT it needs.
    // Seed with the hole-punch/route RTT so first-second frames do not under-report RTT/2.
    let latency = Arc::new(std::sync::Mutex::new(LatencyStats::new(240)));
    let latency_worker = latency.clone();
    let rtt_for_latency = Arc::new(AtomicU32::new(route.rtt_ms as u32));
    let rtt_for_latency_net = rtt_for_latency.clone();

    // Set up batched UDP I/O before returning the handle so setup errors propagate cleanly.
    let batch_sock = BatchSocket::new(socket.clone())
        .map_err(|e| ViewerError::Transport(e.to_string()))?;

    let _dec_thread = std::thread::Builder::new()
        .name(format!("velodesk-dec-{session_id}"))
        .spawn(move || {
            let mut decoder: Option<ActiveDecoder> = None;
            let mut gate = DecoderGate::new();
            let mut yuv444_failures = 0u32;
            let note_failure = |failures: &mut u32, chroma: ChromaFormat| {
                if matches!(chroma, ChromaFormat::Yuv444 | ChromaFormat::Yuv422P10) {
                    *failures += 1;
                    if *failures >= 3 {
                        *failures = 0;
                        need_chroma_fallback_worker.store(true, Ordering::Release);
                    }
                }
            };
            let mut last_kf_raise: Option<Instant> = None;
            let raise_keyframe = |last: &mut Option<Instant>| {
                if last.is_none_or(|t| t.elapsed() >= Duration::from_millis(500)) {
                    *last = Some(Instant::now());
                    need_keyframe_worker.store(true, Ordering::Release);
                }
            };
            while let Ok(DecodeJob {
                is_keyframe,
                full_range,
                frame,
                receive_ms,
                queued_at,
            }) = dec_rx.recv()
            {
                // Rebuild decoder cleanly on codec, chroma/bit-depth, OR dynamic resolution (DRS) changes!
                let need_dec = decoder.as_ref().is_none_or(|(c, ch, w, h, _)| {
                    *c != frame.codec
                        || *ch != frame.chroma
                        || *w != frame.width
                        || *h != frame.height
                });
                if need_dec {
                    match create_hardware_decoder_for_device(
                        frame.codec,
                        frame.width,
                        frame.height,
                        &decoder_device,
                    ) {
                        Ok(d) => {
                            info!(
                                codec = ?frame.codec,
                                chroma = ?frame.chroma,
                                width = frame.width,
                                height = frame.height,
                                zero_copy_gpu,
                                "viewer decoder initialized"
                            );
                            decoder =
                                Some((frame.codec, frame.chroma, frame.width, frame.height, d));
                            gate.on_decoder_recreated();
                            dec_metrics_worker
                                .codec_wire
                                .store(frame.codec as u8, Ordering::Relaxed);
                            dec_metrics_worker
                                .chroma_wire
                                .store(frame.chroma as u8, Ordering::Relaxed);
                        }
                        Err(e) => {
                            warn!(error = %e, codec = ?frame.codec, chroma = ?frame.chroma, "failed to create decoder");
                            note_failure(&mut yuv444_failures, frame.chroma);
                            continue;
                        }
                    }
                }
                if !gate.admit(is_keyframe) {
                    // References are missing: decoding this P-frame would only produce garbage.
                    raise_keyframe(&mut last_kf_raise);
                    continue;
                }
                if let Some((_, _, _, _, dec)) = &mut decoder {
                    let queue_ms = queued_at.elapsed().as_secs_f32() * 1000.0;
                    let decode_start = Instant::now();
                    let dec_res = if zero_copy_gpu {
                        dec.decode_zero_copy(&frame.bitstream)
                    } else {
                        dec.decode(&frame.bitstream)
                    };
                    match dec_res {
                        Ok(mut decoded) => {
                            yuv444_failures = 0;
                            decoded.full_range = decoded.full_range || full_range;
                            if frame.host_latency_us != 0 {
                                let rtt_ms = rtt_for_latency.load(Ordering::Relaxed) as f32;
                                latency_worker
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .push(LatencySample {
                                        host_ms: frame.host_latency_us as f32 / 1000.0,
                                        network_ms: rtt_ms / 2.0 + receive_ms as f32,
                                        decode_ms: queue_ms
                                            + decode_start.elapsed().as_secs_f32() * 1000.0,
                                    });
                            }
                            dec_metrics_worker
                                .width
                                .store(decoded.width as u32, Ordering::Relaxed);
                            dec_metrics_worker
                                .height
                                .store(decoded.height as u32, Ordering::Relaxed);
                            dec_metrics_worker
                                .chroma_wire
                                .store(frame.chroma as u8, Ordering::Relaxed);
                            dec_metrics_worker
                                .decoded_frames
                                .fetch_add(1, Ordering::Relaxed);
                            frame_tx.publish(decoded);
                        }
                        Err(e) => {
                            warn!(error = %e, "decode failed; requesting keyframe");
                            note_failure(&mut yuv444_failures, frame.chroma);
                            gate.on_decode_error();
                            last_kf_raise = None;
                            raise_keyframe(&mut last_kf_raise);
                        }
                    }
                }
            }
        });

    tokio::spawn(async move {
        let mut session = VeloSession::new(crypto, AbrConfig::default());
        let mut clipboard = ClipboardSync::native();
        let start = Instant::now();
        let mut last_rx = Instant::now();
        let mut last_relay_rebind = Instant::now();
        let mut tick = tokio::time::interval(Duration::from_millis(8));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut last_clipboard_poll = Instant::now();
        let mut fps_bytes = 0u64;
        let mut last_hud = Instant::now();
        let mut feed = DecodeFeed::new(dec_tx);
        let mut rx_batch = RecvBatch::new(batch_sock.gro_segments());

        // Announce Viewer hardware/display capabilities + probe LAN MTU immediately.
        let _ = session.send_display_config(&DisplayConfigMsg::Capabilities(viewer_caps), 0);
        if !is_relay {
            let _ = session.probe_mtu(LAN_UDP_PACKET_LEN as u16, 0);
        }

        // Sync Viewer's existing clipboard on connect so pre-copied text can be pasted right away.
        if let Some(initial_text) = clipboard.read_initial_for_sync() {
            if let Ok(payload) = ClipboardPayload::from_utf8_text(&initial_text) {
                let now_ms = start.elapsed().as_millis() as u64;
                let _ = session.enqueue_clipboard(&payload, now_ms);
            }
        }
        flush_viewer_outbound(&batch_sock, peer_addr, &mut session, 64, 0).await;

        loop {
            tokio::select! {
                biased;

                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                Some(cfg_msg) = display_cmd_rx.recv() => {
                    let now_ms = start.elapsed().as_millis() as u64;
                    if session.send_display_config(&cfg_msg, now_ms).is_ok() {
                        flush_viewer_outbound(&batch_sock, peer_addr, &mut session, 32, now_ms).await;
                    }
                }
                Some(()) = clipboard_nudge_rx.recv() => {
                    let now_ms = start.elapsed().as_millis() as u64;
                    last_clipboard_poll = Instant::now();
                    if let Some(text) = clipboard.poll_local_change() {
                        if let Ok(payload) = ClipboardPayload::from_utf8_text(&text) {
                            if session.enqueue_clipboard(&payload, now_ms).is_ok() {
                                flush_viewer_outbound(&batch_sock, peer_addr, &mut session, 64, now_ms).await;
                            }
                        }
                    }
                }
                Some(inp) = input_rx.recv() => {
                    let now_ms = start.elapsed().as_millis() as u64;
                    let translated = mapper.translate(inp);

                    let is_paste_chord = matches!(
                        translated,
                        InputEvent::Key {
                            scancode: 0x19,
                            pressed: true,
                            modifiers,
                        } if (modifiers & (mods::CTRL | mods::META)) != 0
                    ) || matches!(
                        translated,
                        InputEvent::Key {
                            scancode: 0x49,
                            pressed: true,
                            modifiers,
                        } if (modifiers & mods::SHIFT) != 0
                    );
                    if is_paste_chord {
                        last_clipboard_poll = Instant::now();
                        if let Some(text) = clipboard.poll_local_change() {
                            if let Ok(payload) = ClipboardPayload::from_utf8_text(&text) {
                                if session.enqueue_clipboard(&payload, now_ms).is_ok() {
                                    flush_viewer_outbound(&batch_sock, peer_addr, &mut session, 64, now_ms).await;
                                    tokio::time::sleep(Duration::from_millis(25)).await;
                                }
                            }
                        }
                    }

                    session.enqueue_input(translated);
                    flush_viewer_outbound(&batch_sock, peer_addr, &mut session, 32, now_ms).await;
                }
                recv = batch_sock.recv(&mut rx_batch) => {
                    if recv.is_ok() {
                        // One batched read (recvmmsg / GRO / URO where available) per wakeup.
                        rx_batch.for_each(|datagram, _| {
                            fps_bytes += datagram.len() as u64;
                            let ts = start.elapsed().as_millis() as u64;
                            handle_viewer_datagram(
                                datagram,
                                ts,
                                &mut session,
                                &mut last_rx,
                                &mut feed,
                                &cursor_tx,
                                &displays_tx,
                                &mut clipboard,
                                &rtt_for_latency_net,
                                session_id,
                            );
                        });
                        // Immediately flush any P0 responses (MTU Pong / ClipboardAck / Keepalive Pong).
                        if session.scheduler().p0_len() > 0 {
                            let ts = start.elapsed().as_millis() as u64;
                            flush_viewer_outbound(&batch_sock, peer_addr, &mut session, 32, ts).await;
                        }
                    }
                }
                _ = tick.tick() => {
                    let now_ms = start.elapsed().as_millis() as u64;
                    let silent_for = last_rx.elapsed();
                    if silent_for >= Duration::from_secs(30) {
                        warn!(session_id, "host timed out (30s silence); closing viewer session");
                        telemetry_tx.send_modify(|t| t.connected = false);
                        break;
                    }
                    if is_relay
                        && silent_for >= Duration::from_secs(4)
                        && last_relay_rebind.elapsed() >= Duration::from_secs(2)
                    {
                        last_relay_rebind = Instant::now();
                        let _ = socket.send_to(&bind_bytes, relay_addr).await;
                        tracing::debug!(session_id, "viewer re-sent RelayBindPacket after 4s silence");
                    }
                    if need_keyframe.swap(false, Ordering::AcqRel) {
                        let _ = session.request_keyframe(now_ms);
                    }
                    if need_chroma_fallback.swap(false, Ordering::AcqRel) {
                        warn!(session_id, "high-chroma stream not decodable here; requesting 4:2:0");
                        let _ = session.send_display_config(
                            &DisplayConfigMsg::RequestChroma { chroma: ChromaFormat::Yuv420 },
                            now_ms,
                        );
                    }
                    if let Ok(events) = session.tick(now_ms) {
                        dispatch_viewer_events(
                            events,
                            now_ms,
                            &mut session,
                            &mut feed,
                            &cursor_tx,
                            &displays_tx,
                            &mut clipboard,
                            &rtt_for_latency_net,
                            session_id,
                        );
                    }

                    if last_clipboard_poll.elapsed() >= Duration::from_millis(120) {
                        last_clipboard_poll = Instant::now();
                        if let Some(text) = clipboard.poll_local_change() {
                            if let Ok(payload) = ClipboardPayload::from_utf8_text(&text) {
                                if let Err(e) = session.enqueue_clipboard(&payload, now_ms) {
                                    warn!(session_id, error = %e, "failed to enqueue viewer clipboard");
                                } else {
                                    info!(session_id, bytes = text.len(), "queued viewer clipboard text for host");
                                }
                            }
                        }
                    }

                    flush_viewer_outbound(&batch_sock, peer_addr, &mut session, 64, now_ms).await;
                    if last_hud.elapsed() >= Duration::from_secs(1) {
                        let secs = last_hud.elapsed().as_secs_f32().max(0.001);
                        let fps_frames = dec_metrics.decoded_frames.swap(0, Ordering::Relaxed);
                        let last_w = dec_metrics.width.load(Ordering::Relaxed) as u16;
                        let last_h = dec_metrics.height.load(Ordering::Relaxed) as u16;
                        let codec_str = match VideoCodec::try_from(dec_metrics.codec_wire.load(Ordering::Relaxed)) {
                            Ok(VideoCodec::H265) => "H.265",
                            Ok(VideoCodec::H264) => "H.264",
                            Ok(VideoCodec::Av1) => "AV1",
                            Err(_) => "-",
                        };
                        let chroma_str = match ChromaFormat::try_from(dec_metrics.chroma_wire.load(Ordering::Relaxed)) {
                            Ok(ChromaFormat::Yuv444) => "4:4:4",
                            Ok(ChromaFormat::Yuv422P10) => "4:2:2 10b",
                            Ok(ChromaFormat::Yuv420P10) => "10-bit",
                            _ => "4:2:0",
                        };
                        rtt_for_latency_net.store(session.current_rtt_ms() as u32, Ordering::Relaxed);
                        let lat = latency.lock().unwrap_or_else(|e| e.into_inner()).summary();
                        let is_connected = last_rx.elapsed() < Duration::from_secs(10);
                        let _ = telemetry_tx.send(LiveTelemetry {
                            connected: is_connected,
                            route: route_label.clone(),
                            codec: codec_str.into(),
                            chroma: chroma_str.into(),
                            width: last_w,
                            height: last_h,
                            rtt_ms: session.current_rtt_ms(),
                            fps: (fps_frames as f32) / secs,
                            bitrate_mbps: ((fps_bytes as f32) * 8.0 / 1_000_000.0) / secs,
                            fec_recovered_frames: session.stats.video_frames_fec_recovered,
                            dropped_frames: session.stats.video_frames_dropped_timeout,
                            latency_p50_ms: lat.total_p50_ms,
                            latency_p99_ms: lat.total_p99_ms,
                            latency_host_ms: lat.host_p50_ms,
                            latency_network_ms: lat.network_p50_ms,
                            latency_decode_ms: lat.decode_p50_ms,
                        });
                        fps_bytes = 0;
                        last_hud = Instant::now();
                    }
                }
            }
        }
        // Dropping the feed (and its `dec_tx`) cleanly terminates the dedicated OS decoder thread.
        drop(feed);
    });

    Ok(ViewerHandle {
        input_tx,
        clipboard_nudge_tx,
        display_cmd_tx,
        frame_rx: Some(frame_rx),
        cursor_rx: Some(cursor_rx),
        telemetry_rx,
        displays_rx,
        shutdown_tx,
    })
}

async fn flush_viewer_outbound(
    sock: &BatchSocket,
    peer_addr: SocketAddr,
    session: &mut VeloSession,
    max_packets: usize,
    now_ms: u64,
) {
    if let Ok(batch) = session.drain_outbound(max_packets, now_ms) {
        if !batch.is_empty() {
            let wires: Vec<bytes::Bytes> = batch.into_iter().map(|(_, w)| w).collect();
            let _ = sock.send_all(peer_addr, &wires).await;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_viewer_datagram(
    buf: &mut [u8],
    now_ms: u64,
    session: &mut VeloSession,
    last_rx: &mut Instant,
    feed: &mut DecodeFeed,
    cursor_tx: &mpsc::Sender<CursorUpdate>,
    displays_tx: &watch::Sender<RemoteDisplayState>,
    clipboard: &mut ClipboardSync,
    rtt_for_latency: &AtomicU32,
    session_id: u32,
) {
    if let Ok(events) = session.on_datagram_in_place(buf, now_ms) {
        *last_rx = Instant::now();
        dispatch_viewer_events(
            events,
            now_ms,
            session,
            feed,
            cursor_tx,
            displays_tx,
            clipboard,
            rtt_for_latency,
            session_id,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn dispatch_viewer_events(
    events: Vec<SessionEvent>,
    now_ms: u64,
    session: &mut VeloSession,
    feed: &mut DecodeFeed,
    cursor_tx: &mpsc::Sender<CursorUpdate>,
    displays_tx: &watch::Sender<RemoteDisplayState>,
    clipboard: &mut ClipboardSync,
    rtt_for_latency: &AtomicU32,
    session_id: u32,
) {
    for ev in events {
        match ev {
            SessionEvent::VideoFrame {
                frame,
                flags,
                receive_ms,
                ..
            } => {
                let result = feed.push(flags.is_keyframe(), flags.is_full_range(), frame, receive_ms);
                if result == FeedResult::Overflow {
                    warn!(session_id, "decoder queue full; dropping until next keyframe");
                    let _ = session.request_keyframe(now_ms);
                }
            }
            SessionEvent::Cursor(cursor) => {
                let _ = cursor_tx.try_send(cursor);
            }
            SessionEvent::DisplayConfig(DisplayConfigMsg::DisplayList {
                active_display_id,
                displays,
            }) => {
                info!(
                    session_id,
                    active_display_id,
                    count = displays.len(),
                    "received remote host display list"
                );
                let _ = displays_tx.send(RemoteDisplayState {
                    active_display_id,
                    displays,
                });
            }
            SessionEvent::Clipboard(clip) => match clip.decode_utf8_text() {
                Ok(Some(text)) => {
                    if clipboard.apply_remote_text(&text) {
                        info!(session_id, bytes = text.len(), "applied remote clipboard text on viewer");
                    }
                }
                Ok(None) => {}
                Err(e) => warn!(session_id, error = %e, "failed to decode remote clipboard"),
            },
            SessionEvent::MtuUpdated(mtu) => {
                info!(session_id, mtu, "PMTUD upgraded viewer session MTU");
            }
            SessionEvent::RttUpdated(rtt) => {
                rtt_for_latency.store(rtt as u32, Ordering::Relaxed);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{DecodeFeed, DecodeJob, DecoderGate, FeedResult};

    fn job_frame(tag: u8) -> velodesk_protocol::VideoFramePayload {
        velodesk_protocol::VideoFramePayload {
            codec: velodesk_protocol::VideoCodec::H265,
            chroma: velodesk_protocol::ChromaFormat::Yuv420,
            width: 64,
            height: 64,
            ltr_mark_id: 0,
            ltr_ref_id: 0,
            host_latency_us: 0,
            dirty_rects: vec![],
            bitstream: bytes::Bytes::from(vec![tag]),
        }
    }

    #[test]
    fn decode_feed_never_leaves_a_silent_reference_gap() {
        let (tx, rx) = std::sync::mpsc::sync_channel::<DecodeJob>(1);
        let mut feed = DecodeFeed::new(tx);
        assert_eq!(feed.push(true, false, job_frame(1), 0), FeedResult::Sent);
        // Queue full: the frame is dropped, which must be reported so a keyframe gets requested.
        assert_eq!(feed.push(false, false, job_frame(2), 0), FeedResult::Overflow);
        assert_eq!(rx.recv().unwrap().frame.bitstream[0], 1);
        // Frames after the dropped one reference it: hold them back until a keyframe.
        assert_eq!(feed.push(false, false, job_frame(3), 0), FeedResult::Skipped);
        assert!(rx.try_recv().is_err());
        assert_eq!(feed.push(true, true, job_frame(4), 0), FeedResult::Sent);
        let j4 = rx.recv().unwrap();
        assert!(j4.is_keyframe && j4.full_range);
        assert_eq!(feed.push(false, false, job_frame(5), 0), FeedResult::Sent);
        assert_eq!(rx.recv().unwrap().frame.bitstream[0], 5);
    }

    #[test]
    fn decoder_gate_waits_for_keyframe_after_start_and_after_errors() {
        let mut gate = DecoderGate::new();
        assert!(!gate.admit(false), "a fresh decoder cannot start from a P-frame");
        assert!(gate.admit(true));
        assert!(gate.admit(false));
        gate.on_decode_error();
        assert!(!gate.admit(false), "after an error P-frames lack valid references");
        assert!(gate.admit(true));
        assert!(gate.admit(false));
        gate.on_decoder_recreated();
        assert!(!gate.admit(false));
    }

    /// End-to-end LTR loss recovery on real VideoToolbox hardware: the viewer loses frames beyond
    /// recovery, asks for a resync naming its newest confirmed LTR, and the host answers with a small
    /// LTR refresh P-frame instead of an IDR. The lossy decoder's output must match, bit for bit, a
    /// reference decoder that received every frame.
    #[cfg(target_os = "macos")]
    #[test]
    fn ltr_refresh_recovers_lost_frames_bit_exact_without_idr() {
        use std::collections::HashMap;
        use velodesk_capture::FrameSurface;
        use velodesk_codec::{create_hardware_decoder, create_hardware_encoder, EncodeRequest, EncoderConfig};
        use velodesk_protocol::{
            host_accept_handshake, ChromaFormat, DeviceIdentity, PacketFlags, VideoCodec,
            VideoFramePayload, ViewerHandshake,
        };
        use velodesk_transport::{AbrConfig, SessionEvent, VeloSession};

        let (w, h) = (1920u16, 1080u16);
        let mut enc = create_hardware_encoder(EncoderConfig {
            width: w,
            height: h,
            bitrate_bps: 20_000_000,
            fps: 60,
            codec: VideoCodec::H265,
            chroma: ChromaFormat::Yuv420,
            slices_per_frame: 1,
            loss_resilient: true,
            full_range: false,
        })
        .unwrap();
        assert!(enc.supports_ltr(), "VideoToolbox low-latency mode must provide LTR frames");
        let mut reference = create_hardware_decoder(enc.codec(), w, h).unwrap();
        let mut lossy = create_hardware_decoder(enc.codec(), w, h).unwrap();

        let host_id = DeviceIdentity::generate();
        let (v_hs, init) = ViewerHandshake::start(4242);
        let (resp, host_c) = host_accept_handshake(4242, &host_id, &init).unwrap();
        let viewer_c = v_hs.finish(&resp, &host_id.public_key_bytes()).unwrap();
        let mut host = VeloSession::new(host_c, AbrConfig::default());
        let mut viewer = VeloSession::new(viewer_c, AbrConfig::default());

        let frame_bgra = |i: usize| -> bytes::Bytes {
            let mut px = vec![0u8; (w as usize) * (h as usize) * 4];
            for y in 0..h as usize {
                for x in 0..w as usize {
                    let o = (y * w as usize + x) * 4;
                    let in_box = (i * 16..i * 16 + 300).contains(&x) && (300..700).contains(&y);
                    px[o] = if in_box { 240 } else { (x / 4) as u8 };
                    px[o + 1] = if in_box { 40 } else { (y / 4) as u8 };
                    px[o + 2] = if in_box { 70 } else { 120 };
                    px[o + 3] = 255;
                }
            }
            bytes::Bytes::from(px)
        };

        let mut book: HashMap<u16, u64> = HashMap::new();
        let mut next_ltr_id = 1u16;
        let mut acked = 0u16;
        let mut idr_size = 0usize;
        let mut refresh_size = 0usize;
        let mut refresh_req: Option<u16> = None;
        let mut t = 0u64;
        let mut decoded_after_refresh = 0;

        for i in 0..60usize {
            t += 16;
            // Host side: acknowledge what the viewer confirmed, answer resync requests.
            let mut req = EncodeRequest {
                force_keyframe: i == 0,
                ltr_refresh: false,
                is_refinement: false,
            };
            if let Some(id) = refresh_req.take() {
                enc.acknowledge_ltr(book[&id]);
                req.ltr_refresh = true;
            }
            let surface = FrameSurface::CpuBgra(frame_bgra(i));
            let Ok(pkt) = enc.encode_surface_with(&surface, (w as u32) * 4, req) else {
                continue; // rate control dropped the frame
            };
            if req.ltr_refresh {
                assert!(pkt.ltr_refresh && !pkt.is_keyframe, "host must answer with an LTR refresh P-frame");
                refresh_size = pkt.bitstream.len();
            }
            if pkt.is_keyframe {
                idr_size = pkt.bitstream.len();
            }
            let ltr_mark_id = pkt.ltr_token.map_or(0, |tok| {
                let id = next_ltr_id;
                next_ltr_id += 1;
                book.insert(id, tok);
                id
            });
            let mut flags = PacketFlags::NONE;
            if pkt.is_keyframe {
                flags = flags.with(PacketFlags::KEYFRAME);
            }
            if pkt.ltr_refresh {
                flags = flags.with(PacketFlags::LTR_RECOVERY);
            }
            let vf = VideoFramePayload {
                codec: pkt.codec,
                chroma: ChromaFormat::Yuv420,
                width: w,
                height: h,
                ltr_mark_id,
                ltr_ref_id: 0,
                host_latency_us: 0,
                dirty_rects: vec![],
                bitstream: pkt.bitstream.clone(),
            };
            host.send_video_frame(&vf, flags, t).unwrap();
            let wires = host.drain_outbound(4096, t).unwrap();

            // The reference decoder sees every frame.
            let ref_out = reference.decode(&pkt.bitstream).unwrap();

            // Frames 20..=24 are lost on the network (every packet dropped).
            let lost = (20..=24).contains(&i);
            for (_, wire) in &wires {
                if lost {
                    continue;
                }
                for ev in viewer.on_datagram(wire, t + 2).unwrap() {
                    if let SessionEvent::VideoFrame { frame, .. } = ev {
                        let out = lossy.decode(&frame.bitstream).expect("lossy decoder must keep decoding");
                        if i > 24 {
                            assert_eq!(out.data, ref_out.data, "frame {i} differs from reference decode");
                            decoded_after_refresh += 1;
                        }
                    }
                }
            }

            // Viewer timers: feedback (LTR acks), NACKs, loss detection + resync request.
            for step in [6u64, 12] {
                viewer.tick(t + step).unwrap();
                for (_, wire) in viewer.drain_outbound(256, t + step).unwrap() {
                    for ev in host.on_datagram(&wire, t + step).unwrap() {
                        match ev {
                            SessionEvent::FeedbackReceived(fb) if fb.acked_ltr_id != acked => {
                                acked = fb.acked_ltr_id;
                                if let Some(&tok) = book.get(&acked) {
                                    enc.acknowledge_ltr(tok);
                                }
                            }
                            SessionEvent::KeyframeRequested(r) => {
                                assert_ne!(r.preferred_ltr_id, 0, "network loss must ask for an LTR refresh");
                                refresh_req = Some(r.preferred_ltr_id);
                            }
                            _ => {}
                        }
                    }
                }
                // NACK retransmits cannot help: the lost frames are gone for good.
                let _ = host.drain_outbound(4096, t + step).unwrap();
            }
        }

        assert!(viewer.stats.video_frames_dropped_timeout >= 1);
        assert!(decoded_after_refresh >= 10, "stream must resume after the LTR refresh");
        assert!(refresh_size > 0, "an LTR refresh must have been sent");
        println!(
            "LTR recovery: IDR={idr_size}B, LTR refresh={refresh_size}B, frames decoded bit-exact after refresh={decoded_after_refresh}"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn full_pipeline_apple_videotoolbox_over_encrypted_lossy_udp_session() {
        use std::time::Instant;
        use velodesk_codec::{create_hardware_decoder, create_hardware_encoder, EncoderConfig};
        use velodesk_protocol::{
            host_accept_handshake, ChromaFormat, CipherSuite, DeviceIdentity, FeedbackPacket,
            PacketFlags, VideoCodec, VideoFramePayload, ViewerHandshake, LAN_UDP_PACKET_LEN,
        };
        use velodesk_transport::{AbrConfig, SessionEvent, VeloSession};

        let host_id = DeviceIdentity::generate();
        let (v_hs, init) = ViewerHandshake::start(9001);
        let (resp, host_c) = host_accept_handshake(9001, &host_id, &init).unwrap();
        let viewer_c = v_hs.finish(&resp, &host_id.public_key_bytes()).unwrap();
        assert_eq!(host_c.cipher_suite(), CipherSuite::Aes128Gcm);

        let mut host = VeloSession::new(host_c, AbrConfig::default());
        let mut viewer = VeloSession::new(viewer_c, AbrConfig::default());

        // Upgrade MTU via PMTUD to 1440B LAN datagrams.
        host.probe_mtu(LAN_UDP_PACKET_LEN as u16, 1).unwrap();
        for (_, wire) in host.drain_outbound(8, 1).unwrap() {
            let _ = viewer.on_datagram(&wire, 2).unwrap();
        }
        for (_, wire) in viewer.drain_outbound(8, 2).unwrap() {
            let _ = host.on_datagram(&wire, 3).unwrap();
        }
        assert_eq!(host.video_mtu(), LAN_UDP_PACKET_LEN);

        // Turn on 20% adaptive Striped SIMD FEC via 5% loss feedback.
        host.abr_mut().on_feedback(
            &FeedbackPacket {
                rtt_ms: 20,
                delay_gradient_ms: 0,
                loss_permille: 50,
                recv_bps: 60_000_000,
                acked_ltr_id: 0,
                acked_frame_id: 0,
                ..Default::default()
            },
            10,
        );

        let w = 1920u16;
        let h = 1080u16;
        let mut bgra = vec![0u8; (w as usize) * (h as usize) * 4];
        for y in 0..(h as usize) {
            for x in 0..(w as usize) {
                let off = (y * (w as usize) + x) * 4;
                let in_card = (200..1720).contains(&x) && (120..960).contains(&y);
                if in_card {
                    bgra[off] = 42;
                    bgra[off + 1] = 32;
                    bgra[off + 2] = 24;
                } else {
                    bgra[off] = ((x / 8) & 0xFF) as u8;
                    bgra[off + 1] = ((y / 6) & 0xFF) as u8;
                    bgra[off + 2] = 28;
                }
                bgra[off + 3] = 255;
            }
        }
        let mut enc = create_hardware_encoder(EncoderConfig {
            width: w,
            height: h,
            bitrate_bps: 8_000_000,
            fps: 60,
            codec: VideoCodec::H265,
            chroma: ChromaFormat::Yuv420,
            slices_per_frame: 1,
            loss_resilient: false,
            full_range: false,
        })
        .unwrap();
        let mut dec = create_hardware_decoder(enc.codec(), w, h).unwrap();

        let encoded = enc.encode_bgra(&bgra, (w as u32) * 4, true).unwrap();
        let vf = VideoFramePayload {
            codec: encoded.codec,
            chroma: ChromaFormat::Yuv420,
            width: w,
            height: h,
            ltr_mark_id: 1,
            ltr_ref_id: 0,
            host_latency_us: 0,
            dirty_rects: vec![],
            bitstream: encoded.bitstream,
        };
        host.send_video_frame(&vf, PacketFlags::NONE.with(PacketFlags::KEYFRAME), 100)
            .unwrap();
        let packets = host.drain_outbound(512, 100).unwrap();
        // This simple synthetic image makes a small IDR under rate-limited VideoToolbox (~3 KB):
        // it still spans several shards plus parity, so FEC recovery is exercised.
        assert!(packets.len() >= 3, "1080p IDR should span multiple MTU shards");

        let mut idr_recovered_via_fec = false;
        for (idx, (_, wire)) in packets.into_iter().enumerate() {
            if idx % 10 == 1 {
                continue;
            }
            for ev in viewer.on_datagram(&wire, 110).unwrap() {
                if let SessionEvent::VideoFrame {
                    frame,
                    recovered_via_fec,
                    ..
                } = ev
                {
                    let out = dec.decode(&frame.bitstream).unwrap();
                    assert_eq!(out.width, w);
                    assert_eq!(out.height, h);
                    idr_recovered_via_fec = recovered_via_fec;
                }
            }
        }
        assert!(idr_recovered_via_fec, "1080p IDR with 10% UDP drop must recover via Striped RS-FEC");

        // Verify giant 600KB 4K keyframe recovers with 10% loss via Striped SIMD RS-FEC!
        let giant_vf = VideoFramePayload {
            codec: VideoCodec::H265,
            chroma: ChromaFormat::Yuv444,
            width: 3840,
            height: 2160,
            ltr_mark_id: 2,
            ltr_ref_id: 0,
            host_latency_us: 0,
            dirty_rects: vec![],
            bitstream: bytes::Bytes::from(vec![0x5Au8; 600_000]),
        };
        host.send_video_frame(&giant_vf, PacketFlags::NONE.with(PacketFlags::KEYFRAME), 150)
            .unwrap();
        let giant_pkts = host.drain_outbound(2048, 150).unwrap();
        assert!(giant_pkts.len() > 500);
        let mut giant_ok = false;
        let mut giant_fec = false;
        for (idx, (_, wire)) in giant_pkts.into_iter().enumerate() {
            if idx % 10 == 2 {
                continue; // 10% loss across all 4K stripes!
            }
            for ev in viewer.on_datagram(&wire, 160).unwrap() {
                if let SessionEvent::VideoFrame {
                    frame,
                    recovered_via_fec,
                    ..
                } = ev
                {
                    assert_eq!(frame.bitstream.len(), 600_000);
                    giant_ok = true;
                    giant_fec = recovered_via_fec;
                }
            }
        }
        assert!(giant_ok && giant_fec, "600KB 4K keyframe with 10% loss must recover via Striped RS-FEC");

        // Measure steady-state 1080p P-frame full pipeline.
        let mut sum_ms = 0.0f64;
        let runs = 5usize;
        for i in 0..runs {
            let stripe = ((i * 120) % (h as usize)) * (w as usize) * 4;
            let end = (stripe + 80_000).min(bgra.len());
            for b in &mut bgra[stripe..end] {
                *b = b.wrapping_add(29);
            }
            let t0 = Instant::now();
            let p_enc = enc.encode_bgra(&bgra, (w as u32) * 4, false).unwrap();
            let p_vf = VideoFramePayload {
                codec: p_enc.codec,
                chroma: ChromaFormat::Yuv420,
                width: w,
                height: h,
                ltr_mark_id: 0,
                ltr_ref_id: 0,
                host_latency_us: 0,
                dirty_rects: vec![],
                bitstream: p_enc.bitstream,
            };
            let ts = 200 + (i as u64) * 16;
            host.send_video_frame(&p_vf, PacketFlags::NONE, ts).unwrap();
            let pkts = host.drain_outbound(256, ts).unwrap();
            let mut got = false;
            for (idx, (_, wire)) in pkts.into_iter().enumerate() {
                if idx % 10 == 1 {
                    continue;
                }
                for ev in viewer.on_datagram(&wire, ts + 2).unwrap() {
                    if let SessionEvent::VideoFrame { frame, .. } = ev {
                        let out = dec.decode(&frame.bitstream).unwrap();
                        assert_eq!(out.width, w);
                        got = true;
                    }
                }
            }
            assert!(got);
            sum_ms += t0.elapsed().as_secs_f64() * 1000.0;
        }
        println!(
            "Steady-state 1080p {:?} FULL PIPELINE (HW encode + AES-128-GCM + Striped SIMD FEC + 10% UDP drop + HW decode): avg={:.2}ms",
            enc.codec(),
            sum_ms / (runs as f64)
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn benchmark_4k_120fps_transport_aes_gcm_and_striped_simd_fec() {
        use std::time::Instant;
        use velodesk_codec::{create_hardware_decoder, create_hardware_encoder, EncoderConfig};
        use velodesk_protocol::{
            host_accept_handshake, ChromaFormat, DeviceIdentity, FeedbackPacket, PacketFlags,
            VideoCodec, VideoFramePayload, ViewerHandshake, LAN_UDP_PACKET_LEN,
        };
        use velodesk_transport::{AbrConfig, SessionEvent, VeloSession};

        let host_id = DeviceIdentity::generate();
        let (v_hs, init) = ViewerHandshake::start(9044);
        let (resp, host_c) = host_accept_handshake(9044, &host_id, &init).unwrap();
        let viewer_c = v_hs.finish(&resp, &host_id.public_key_bytes()).unwrap();

        let mut host = VeloSession::new(host_c, AbrConfig::default());
        let mut viewer = VeloSession::new(viewer_c, AbrConfig::default());
        host.probe_mtu(LAN_UDP_PACKET_LEN as u16, 1).unwrap();
        for (_, wire) in host.drain_outbound(4, 1).unwrap() {
            let _ = viewer.on_datagram(&wire, 2).unwrap();
        }
        for (_, wire) in viewer.drain_outbound(4, 2).unwrap() {
            let _ = host.on_datagram(&wire, 3).unwrap();
        }

        // 1. Real 4K (3840x2160) Apple Silicon VideoToolbox HEVC encode -> 10% lossy AES-GCM + Striped FEC -> decode!
        let w = 3840u16;
        let h = 2160u16;
        let mut bgra = vec![0u8; (w as usize) * (h as usize) * 4];
        for y in 0..(h as usize) {
            let row = y * (w as usize) * 4;
            for x in 0..(w as usize) {
                let off = row + x * 4;
                bgra[off] = ((x >> 3) & 0xFF) as u8;
                bgra[off + 1] = ((y >> 3) & 0xFF) as u8;
                bgra[off + 2] = (((x + y) >> 4) & 0xFF) as u8;
                bgra[off + 3] = 255;
            }
        }

        host.abr_mut().set_video_geometry(w, h);
        host.abr_mut().on_feedback(
            &FeedbackPacket {
                rtt_ms: 2,
                delay_gradient_ms: 0,
                loss_permille: 50, // Enable 20% Striped SIMD FEC
                recv_bps: 100_000_000,
                acked_ltr_id: 0,
                acked_frame_id: 0,
                ..Default::default()
            },
            10,
        );

        let mut enc = create_hardware_encoder(EncoderConfig {
            width: w,
            height: h,
            bitrate_bps: 60_000_000,
            fps: 120,
            codec: VideoCodec::H265,
            chroma: ChromaFormat::Yuv420,
            slices_per_frame: 1,
            loss_resilient: false,
            full_range: false,
        })
        .expect("Apple Silicon 4K@120 HEVC hardware encoder must initialize");
        let mut dec = create_hardware_decoder(enc.codec(), w, h)
            .expect("Apple Silicon 4K HEVC hardware decoder must initialize");

        let t_idr = Instant::now();
        let idr = enc.encode_bgra(&bgra, (w as u32) * 4, true).unwrap();
        let idr_enc_ms = t_idr.elapsed().as_secs_f64() * 1000.0;
        let idr_bytes = idr.bitstream.len();

        let idr_vf = VideoFramePayload {
            codec: idr.codec,
            chroma: ChromaFormat::Yuv420,
            width: w,
            height: h,
            ltr_mark_id: 1,
            ltr_ref_id: 0,
            host_latency_us: 0,
            dirty_rects: vec![],
            bitstream: idr.bitstream,
        };
        let t_tx = Instant::now();
        host.send_video_frame(&idr_vf, PacketFlags::NONE.with(PacketFlags::KEYFRAME), 50)
            .unwrap();
        let pkts = host.drain_outbound(2048, 50).unwrap();
        let tx_ms = t_tx.elapsed().as_secs_f64() * 1000.0;

        let t_rx = Instant::now();
        let mut decoded_4k = false;
        for (idx, (_, wire)) in pkts.into_iter().enumerate() {
            if idx % 10 == 1 {
                continue; // 10% packet drop
            }
            let mut raw = wire.to_vec();
            for ev in viewer.on_datagram_in_place(&mut raw, 52).unwrap() {
                if let SessionEvent::VideoFrame { frame, .. } = ev {
                    let out = dec.decode(&frame.bitstream).unwrap();
                    assert_eq!((out.width, out.height), (w, h));
                    decoded_4k = true;
                }
            }
        }
        let rx_dec_ms = t_rx.elapsed().as_secs_f64() * 1000.0;
        assert!(decoded_4k, "4K HEVC IDR under 10% drop must decode cleanly");

        // 2. Pure transport-layer 4K@120fps 100Mbps throughput benchmark (120 frames x 105KB = ~100 Mbps).
        let frame_payload = VideoFramePayload {
            codec: VideoCodec::H265,
            chroma: ChromaFormat::Yuv420,
            width: w,
            height: h,
            ltr_mark_id: 0,
            ltr_ref_id: 0,
            host_latency_us: 0,
            dirty_rects: vec![],
            bitstream: bytes::Bytes::from(vec![0x3Cu8; 105_000]),
        };
        let t_bench = Instant::now();
        let mut total_wire_bytes = 0usize;
        for i in 0..120u64 {
            let ts = 1000 + i * 8;
            host.send_video_frame(&frame_payload, PacketFlags::NONE, ts)
                .unwrap();
            let batch = host.drain_outbound(512, ts).unwrap();
            let mut got = false;
            for (idx, (_, wire)) in batch.into_iter().enumerate() {
                total_wire_bytes += wire.len();
                if idx % 10 == 0 {
                    continue; // Sustained 10% loss + Striped SIMD FEC recovery!
                }
                let mut raw = wire.to_vec();
                for ev in viewer.on_datagram_in_place(&mut raw, ts + 1).unwrap() {
                    if let SessionEvent::VideoFrame { frame, .. } = ev {
                        assert_eq!(frame.bitstream.len(), 105_000);
                        got = true;
                    }
                }
            }
            assert!(got);
        }
        let bench_ms = t_bench.elapsed().as_secs_f64() * 1000.0;
        let throughput_mbps = (total_wire_bytes as f64) * 8.0 / (bench_ms * 1000.0);
        println!(
            "4K (3840x2160) Apple HEVC IDR ({}B): enc={:.2}ms, tx_fec_aes={:.2}ms, rx_fec_dec={:.2}ms | 120fps@100Mbps 10%-loss transport (1s simulated): took {:.1}ms ({:.0} Mbps capacity)",
            idr_bytes, idr_enc_ms, tx_ms, rx_dec_ms, bench_ms, throughput_mbps
        );
    }
}
