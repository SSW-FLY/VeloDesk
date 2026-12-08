use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;
use tracing::{info, warn};
use velodesk_codec::{create_hardware_decoder, DecodedFrame, VideoDecoder};
use velodesk_input::keymap::mods;
use velodesk_input::{ClipboardSync, CrossOsMapper, PlatformOs};
use velodesk_protocol::{
    AuthChallenge, CandidateKind, ClipboardPayload, DeviceId, HandshakeResp, IceCandidate,
    InputEvent, MsgType, PacketFlags, PacketHeader, PasswordVerifier, RelayBindPacket, RelayToken,
    SignalingMessage, VideoCodec, ViewerHandshake, WirePacket,
};
use velodesk_transport::{
    discover_local_lan_candidates, race_udp_hole_punch, stun_discover_reflexive, AbrConfig,
    SessionEvent, VeloSession,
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
    pub route: String, // "LAN P2P" / "IPv4 P2P" / "Aliyun Relay"
    pub codec: String, // "H.265" / "H.264"
    pub width: u16,
    pub height: u16,
    pub rtt_ms: u16,
    pub fps: f32,
    pub bitrate_mbps: f32,
    pub fec_recovered_frames: u64,
    pub dropped_frames: u64,
}

impl Default for LiveTelemetry {
    fn default() -> Self {
        Self {
            connected: false,
            route: "Connecting".into(),
            codec: "-".into(),
            width: 0,
            height: 0,
            rtt_ms: 0,
            fps: 0.0,
            bitrate_mbps: 0.0,
            fec_recovered_frames: 0,
            dropped_frames: 0,
        }
    }
}

pub struct ViewerHandle {
    pub input_tx: mpsc::UnboundedSender<InputEvent>,
    pub clipboard_nudge_tx: mpsc::UnboundedSender<()>,
    frame_rx: Option<mpsc::Receiver<DecodedFrame>>,
    pub telemetry_rx: watch::Receiver<LiveTelemetry>,
    shutdown_tx: watch::Sender<bool>,
}

impl ViewerHandle {
    pub fn take_frame_rx(&mut self) -> Option<mpsc::Receiver<DecodedFrame>> {
        self.frame_rx.take()
    }

    pub fn sync_clipboard_now(&self) {
        let _ = self.clipboard_nudge_tx.send(());
    }

    pub fn disconnect(&self) {
        let _ = self.shutdown_tx.send(true);
    }
}

/// Establishes an end-to-end encrypted, UDP-first VeloDesk viewer session to a 9-digit DeviceId.
pub async fn connect_viewer(params: ConnectParams) -> Result<ViewerHandle> {
    let socket = Arc::new(
        UdpSocket::bind("0.0.0.0:0")
            .await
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

    // 3. Race IPv4 P2P UDP hole punch (800ms budget) -> seamless Relay fallback!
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

    // 4. Perform 1-RTT E2EE Handshake (verifies Host's Ed25519 identity pubkey!).
    //    Retries across 4.2s and auto-rescues via Relay if direct path is blocked asymmetrically.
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
            // If direct P2P handshake got no reply after 4 attempts (~1.4s), seamlessly switch to Relay!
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
    // Append Viewer PlatformOs byte (33rd byte; older hosts safely ignore trailing byte).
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
    info!(
        session_id,
        route = %route_label,
        %peer_addr,
        ?viewer_os,
        ?host_os,
        "Viewer authenticated! streaming live"
    );

    let (input_tx, mut input_rx) = mpsc::unbounded_channel::<InputEvent>();
    let (clipboard_nudge_tx, mut clipboard_nudge_rx) = mpsc::unbounded_channel::<()>();
    let (frame_tx, frame_rx) = mpsc::channel::<DecodedFrame>(3);
    let (telemetry_tx, telemetry_rx) = watch::channel(LiveTelemetry {
        connected: true,
        route: route_label.clone(),
        rtt_ms: route.rtt_ms,
        ..LiveTelemetry::default()
    });
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

    tokio::spawn(async move {
        let mut session = VeloSession::new(crypto, AbrConfig::default());
        let mut decoder: Option<(VideoCodec, Box<dyn VideoDecoder>)> = None;
        let mut clipboard = ClipboardSync::native();
        let start = Instant::now();
        let mut tick = tokio::time::interval(Duration::from_millis(10));
        let mut last_clipboard_poll = Instant::now();
        let mut fps_frames = 0u32;
        let mut fps_bytes = 0u64;
        let mut last_hud = Instant::now();
        let mut buf = [0u8; 2048];
        let mut last_w = 0u16;
        let mut last_h = 0u16;

        // Sync Viewer's existing clipboard on connect so pre-copied text can be pasted right away.
        if let Some(initial_text) = clipboard.read_initial_for_sync() {
            if let Ok(payload) = ClipboardPayload::from_utf8_text(&initial_text) {
                let now_ms = start.elapsed().as_millis() as u64;
                if session.enqueue_clipboard(&payload, now_ms).is_ok() {
                    if let Ok(batch) = session.drain_outbound(32, now_ms) {
                        for (_, wire) in batch {
                            let _ = socket.send_to(&wire, peer_addr).await;
                        }
                    }
                }
            }
        }

        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                Some(()) = clipboard_nudge_rx.recv() => {
                    let now_ms = start.elapsed().as_millis() as u64;
                    last_clipboard_poll = Instant::now();
                    if let Some(text) = clipboard.poll_local_change() {
                        if let Ok(payload) = ClipboardPayload::from_utf8_text(&text) {
                            if session.enqueue_clipboard(&payload, now_ms).is_ok() {
                                if let Ok(batch) = session.drain_outbound(32, now_ms) {
                                    for (_, wire) in batch {
                                        let _ = socket.send_to(&wire, peer_addr).await;
                                    }
                                }
                            }
                        }
                    }
                }
                Some(inp) = input_rx.recv() => {
                    let now_ms = start.elapsed().as_millis() as u64;
                    let translated = mapper.translate(inp);

                    // Flush any freshly copied local clipboard text RIGHT BEFORE a paste shortcut
                    // (Cmd+V / Ctrl+V / Shift+Insert) so the remote host receives the clipboard first!
                    let is_paste_chord = matches!(
                        translated,
                        InputEvent::Key {
                            scancode: 0x19, // HID 'V'
                            pressed: true,
                            modifiers,
                        } if (modifiers & (mods::CTRL | mods::META)) != 0
                    ) || matches!(
                        translated,
                        InputEvent::Key {
                            scancode: 0x49, // HID Insert
                            pressed: true,
                            modifiers,
                        } if (modifiers & mods::SHIFT) != 0
                    );
                    if is_paste_chord {
                        last_clipboard_poll = Instant::now();
                        if let Some(text) = clipboard.poll_local_change() {
                            if let Ok(payload) = ClipboardPayload::from_utf8_text(&text) {
                                if session.enqueue_clipboard(&payload, now_ms).is_ok() {
                                    if let Ok(batch) = session.drain_outbound(64, now_ms) {
                                        for (_, wire) in batch {
                                            let _ = socket.send_to(&wire, peer_addr).await;
                                        }
                                    }
                                    // Brief head-start so the remote OS writes the clipboard before Ctrl/Cmd+V lands.
                                    tokio::time::sleep(Duration::from_millis(25)).await;
                                }
                            }
                        }
                    }

                    session.enqueue_input(translated);
                    if let Ok(batch) = session.drain_outbound(32, now_ms) {
                        for (_, wire) in batch {
                            let _ = socket.send_to(&wire, peer_addr).await;
                        }
                    }
                }
                recv = socket.recv_from(&mut buf) => {
                    if let Ok((n, _)) = recv {
                        fps_bytes += n as u64;
                        let now_ms = start.elapsed().as_millis() as u64;
                        if let Ok(events) = session.on_datagram(&buf[..n], now_ms) {
                            for ev in events {
                                match ev {
                                    SessionEvent::VideoFrame { frame, .. } => {
                                        let need_dec = decoder
                                            .as_ref()
                                            .is_none_or(|(c, _)| *c != frame.codec);
                                        if need_dec {
                                            if let Ok(d) = create_hardware_decoder(frame.codec, frame.width, frame.height) {
                                                decoder = Some((frame.codec, d));
                                            }
                                        }
                                        if let Some((_, dec)) = &mut decoder {
                                            match dec.decode(&frame.bitstream) {
                                                Ok(decoded) => {
                                                    last_w = decoded.width;
                                                    last_h = decoded.height;
                                                    fps_frames += 1;
                                                    let _ = frame_tx.try_send(decoded);
                                                }
                                                Err(e) => {
                                                    warn!(error = %e, "decoder waiting for next IDR");
                                                }
                                            }
                                        }
                                    }
                                    SessionEvent::Clipboard(clip) => {
                                        match clip.decode_utf8_text() {
                                            Ok(Some(text)) => {
                                                if clipboard.apply_remote_text(&text) {
                                                    info!(
                                                        session_id,
                                                        bytes = text.len(),
                                                        "applied remote clipboard text on viewer"
                                                    );
                                                }
                                            }
                                            Ok(None) => {}
                                            Err(e) => {
                                                warn!(session_id, error = %e, "failed to decode remote clipboard");
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }
                _ = tick.tick() => {
                    let now_ms = start.elapsed().as_millis() as u64;
                    let _ = session.tick(now_ms);

                    // Poll viewer OS clipboard cheaply (~8Hz) for Viewer -> Host sync.
                    if last_clipboard_poll.elapsed() >= Duration::from_millis(120) {
                        last_clipboard_poll = Instant::now();
                        if let Some(text) = clipboard.poll_local_change() {
                            if let Ok(payload) = ClipboardPayload::from_utf8_text(&text) {
                                if let Err(e) = session.enqueue_clipboard(&payload, now_ms) {
                                    warn!(session_id, error = %e, "failed to enqueue viewer clipboard");
                                } else {
                                    info!(
                                        session_id,
                                        bytes = text.len(),
                                        "queued viewer clipboard text for host"
                                    );
                                }
                            }
                        }
                    }

                    if let Ok(batch) = session.drain_outbound(32, now_ms) {
                        for (_, wire) in batch {
                            let _ = socket.send_to(&wire, peer_addr).await;
                        }
                    }
                    if last_hud.elapsed() >= Duration::from_secs(1) {
                        let secs = last_hud.elapsed().as_secs_f32().max(0.001);
                        let codec_str = match decoder.as_ref().map(|(c, _)| *c) {
                            Some(VideoCodec::H265) => "H.265",
                            Some(VideoCodec::H264) => "H.264",
                            Some(VideoCodec::Av1) => "AV1",
                            None => "-",
                        };
                        let _ = telemetry_tx.send(LiveTelemetry {
                            connected: true,
                            route: route_label.clone(),
                            codec: codec_str.into(),
                            width: last_w,
                            height: last_h,
                            rtt_ms: session.current_rtt_ms(),
                            fps: (fps_frames as f32) / secs,
                            bitrate_mbps: ((fps_bytes as f32) * 8.0 / 1_000_000.0) / secs,
                            fec_recovered_frames: session.stats.video_frames_fec_recovered,
                            dropped_frames: session.stats.video_frames_dropped_timeout,
                        });
                        fps_frames = 0;
                        fps_bytes = 0;
                        last_hud = Instant::now();
                    }
                }
            }
        }
    });

    Ok(ViewerHandle {
        input_tx,
        clipboard_nudge_tx,
        frame_rx: Some(frame_rx),
        telemetry_rx,
        shutdown_tx,
    })
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "macos")]
    #[test]
    fn full_pipeline_apple_videotoolbox_over_encrypted_lossy_udp_session() {
        use std::time::Instant;
        use velodesk_codec::{create_hardware_decoder, create_hardware_encoder, EncoderConfig};
        use velodesk_protocol::{
            host_accept_handshake, ChromaFormat, DeviceIdentity, FeedbackPacket, PacketFlags,
            VideoCodec, VideoFramePayload, ViewerHandshake,
        };
        use velodesk_transport::{AbrConfig, SessionEvent, VeloSession};

        let host_id = DeviceIdentity::generate();
        let (v_hs, init) = ViewerHandshake::start(9001);
        let (resp, host_c) = host_accept_handshake(9001, &host_id, &init).unwrap();
        let viewer_c = v_hs.finish(&resp, &host_id.public_key_bytes()).unwrap();

        let mut host = VeloSession::new(host_c, AbrConfig::default());
        let mut viewer = VeloSession::new(viewer_c, AbrConfig::default());

        // Turn on 20% adaptive FEC via 5% loss feedback.
        host.abr_mut().on_feedback(
            &FeedbackPacket {
                rtt_ms: 20,
                delay_gradient_ms: 0,
                loss_permille: 50,
                recv_bps: 10_000_000,
                acked_ltr_id: 0,
                acked_frame_id: 0,
            },
            10,
        );

        let w = 1920u16;
        let h = 1080u16;
        let mut bgra = vec![0u8; (w as usize) * (h as usize) * 4];
        // Smooth desktop-like gradient + UI card regions (realistic 1080p IDR ~45-90KB).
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
        })
        .unwrap();
        let mut dec = create_hardware_decoder(enc.codec(), w, h).unwrap();

        // Warm-up IDR frame through full encrypted + 10% lossy UDP + RS-FEC pipeline!
        let encoded = enc.encode_bgra(&bgra, (w as u32) * 4, true).unwrap();
        let vf = VideoFramePayload {
            codec: encoded.codec,
            chroma: ChromaFormat::Yuv420,
            width: w,
            height: h,
            ltr_mark_id: 1,
            ltr_ref_id: 0,
            dirty_rects: vec![],
            bitstream: encoded.bitstream,
        };
        host.send_video_frame(&vf, PacketFlags::NONE.with(PacketFlags::KEYFRAME), 100)
            .unwrap();
        let packets = host.drain_outbound(512, 100).unwrap();
        assert!(packets.len() >= 10, "1080p IDR should span multiple MTU shards");

        let mut idr_recovered_via_fec = false;
        for (idx, (_, wire)) in packets.into_iter().enumerate() {
            if idx % 10 == 1 {
                continue; // Drop 10% of encrypted UDP datagrams!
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
        assert!(idr_recovered_via_fec, "1080p IDR with 10% UDP drop must recover via RS-FEC");

        // Also verify a giant >300KB high-entropy 4K-sized frame fragments & reassembles without PayloadTooLarge!
        let giant_vf = VideoFramePayload {
            codec: VideoCodec::H265,
            chroma: ChromaFormat::Yuv444,
            width: 3840,
            height: 2160,
            ltr_mark_id: 2,
            ltr_ref_id: 0,
            dirty_rects: vec![],
            bitstream: bytes::Bytes::from(vec![0x5Au8; 320_000]),
        };
        host.send_video_frame(&giant_vf, PacketFlags::NONE.with(PacketFlags::KEYFRAME), 150)
            .unwrap();
        let giant_pkts = host.drain_outbound(512, 150).unwrap();
        assert!(giant_pkts.len() > 250);
        let mut giant_ok = false;
        for (_, wire) in giant_pkts {
            for ev in viewer.on_datagram(&wire, 160).unwrap() {
                if let SessionEvent::VideoFrame { frame, .. } = ev {
                    assert_eq!(frame.bitstream.len(), 320_000);
                    giant_ok = true;
                }
            }
        }
        assert!(giant_ok, "giant 320KB 4K keyframe must reassemble cleanly");

        // Measure steady-state 1080p P-frame full pipeline (HW encode + ChaCha20 + FEC + 10% loss + HW decode).
        let mut sum_ms = 0.0f64;
        let runs = 5usize;
        for i in 0..runs {
            // Simulate realistic window drag / scroll mutation across the frame.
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
            "Steady-state 1080p {:?} FULL PIPELINE (HW encode + ChaCha20 + RS-FEC + 10% UDP drop + HW decode): avg={:.2}ms",
            enc.codec(),
            sum_ms / (runs as f64)
        );
    }
}
