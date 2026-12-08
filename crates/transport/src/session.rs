use std::collections::HashMap;

use bytes::{Bytes, BytesMut};
use velodesk_protocol::{
    fragment_frame_with_mtu, CipherSuite, ClipboardAckPacket, ClipboardPayload, CursorUpdate,
    DisplayConfigMsg, FeedbackPacket, InputEvent, KeepalivePacket, KeyframeReq, MsgType,
    MtuProbePacket, NackPacket, PacketFlags, PacketHeader, ProtocolError, SessionCrypto,
    VideoFramePayload, VideoSlicePayload, WirePacket, AEAD_TAG_LEN, DEFAULT_UDP_PACKET_LEN,
    HEADER_LEN, MAX_PLAINTEXT_PAYLOAD_LEN, MAX_UDP_PACKET_LEN,
};

use crate::abr::{AbrConfig, AbrController};
use crate::error::Result;
use crate::nack::{LossTracker, RetransmitCache};
use crate::pacer::Pacer;
use crate::scheduler::{OutboundItem, Priority, PriorityScheduler};
use crate::video_rx::{DeliveredFrame, VideoReceiver};

const MAX_CLIPBOARD_CHUNK_LEN: usize = 1024;
const MAX_CLIPBOARD_CHUNKS: usize = 2048;
const SMALL_CLIPBOARD_P0_CHUNKS: usize = 4;
const CLIPBOARD_RECV_TIMEOUT_MS: u64 = 5_000;
const CLIPBOARD_NACK_INTERVAL_MS: u64 = 80;
const CLIPBOARD_MAX_RETRIES: u8 = 8;

struct OutboundClipboard {
    transfer_id: u32,
    chunks: Vec<WirePacket>,
    last_tx_ms: u64,
    retries: u8,
    use_p0: bool,
}

struct InboundClipboard {
    transfer_id: u32,
    total_chunks: usize,
    chunks: HashMap<usize, Bytes>,
    first_seen_ms: u64,
    last_nack_ms: u64,
}

/// High-level events produced by `VeloSession` when datagrams arrive or timers tick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionEvent {
    VideoFrame {
        frame_id: u32,
        flags: PacketFlags,
        recovered_via_fec: bool,
        /// First packet -> decodable, in ms (includes FEC / NACK / reorder waits).
        receive_ms: u32,
        frame: VideoFramePayload,
    },
    Input(InputEvent),
    Cursor(CursorUpdate),
    Clipboard(ClipboardPayload),
    /// Capability negotiation or runtime viewport/stream parameter update (P0).
    DisplayConfig(DisplayConfigMsg),
    /// Path MTU Discovery verified a larger non-fragmented UDP datagram size (e.g. 1440B on LAN).
    MtuUpdated(usize),
    /// Receiver lost a frame it could not recover in time (or its decoder failed) and asks the
    /// sender for a keyframe (or LTR-based recovery frame).
    KeyframeRequested(KeyframeReq),
    /// Periodic congestion telemetry received from peer (already fed into `AbrController`).
    FeedbackReceived(FeedbackPacket),
    /// RTT measurement refreshed from Keepalive Pong.
    RttUpdated(u16),
}

/// Session-level counters for live UI HUD & stress testing.
#[derive(Debug, Clone, Copy, Default)]
pub struct SessionStats {
    pub video_frames_sent: u64,
    pub video_frames_received: u64,
    pub video_slices_sent: u64,
    pub video_slices_received: u64,
    pub video_frames_fec_recovered: u64,
    /// Frames declared lost (missed the reassembly deadline or never arrived) while in sync.
    pub video_frames_dropped_timeout: u64,
    /// Complete frames thrown away because a frame they reference was lost.
    pub video_frames_discarded: u64,
    pub keyframe_requests_sent: u64,
    pub nack_packets_sent: u64,
    pub nack_retransmits_sent: u64,
    pub input_events_sent: u64,
    pub input_events_received: u64,
    pub bytes_sent: u64,
    pub bytes_received: u64,
}

/// Complete encrypted, UDP-first VeloDesk session state machine.
/// Drives fragmentation, adaptive RS-FEC, 200ms NACK cache, LTR recovery, ABR, and P0/P1/P2 scheduling.
pub struct VeloSession {
    crypto: SessionCrypto,
    scheduler: PriorityScheduler,
    retransmit_cache: RetransmitCache,
    video_rx: VideoReceiver,
    loss_tracker: LossTracker,
    abr: AbrController,
    next_video_frame_id: u32,
    next_slice_picture_id: u32,
    next_control_seq: u32,
    next_clipboard_id: u32,
    next_mtu_probe_id: u32,
    video_mtu: usize,
    outbound_clipboard: Option<OutboundClipboard>,
    inbound_clipboard: Option<InboundClipboard>,
    last_keyframe_req_ms: Option<u64>,
    last_keyframe_req_ltr: Option<u16>,
    /// `(peer send_ts_ms, local receive time)` of the latest peer feedback, echoed back for RTT.
    last_peer_feedback: Option<(u32, u64)>,
    last_completed_clipboard_id: u32,
    last_feedback_sent_ms: u64,
    last_keepalive_sent_ms: u64,
    pub stats: SessionStats,
}

impl VeloSession {
    pub fn new(crypto: SessionCrypto, abr_cfg: AbrConfig) -> Self {
        Self {
            crypto,
            scheduler: PriorityScheduler::default(),
            retransmit_cache: RetransmitCache::new(350),
            video_rx: VideoReceiver::new(100),
            loss_tracker: LossTracker::new(),
            abr: AbrController::new(abr_cfg),
            next_video_frame_id: 1,
            next_slice_picture_id: 1,
            next_control_seq: 1,
            next_clipboard_id: 1,
            next_mtu_probe_id: 1,
            video_mtu: DEFAULT_UDP_PACKET_LEN,
            outbound_clipboard: None,
            inbound_clipboard: None,
            last_keyframe_req_ms: None,
            last_keyframe_req_ltr: None,
            last_peer_feedback: None,
            last_completed_clipboard_id: 0,
            last_feedback_sent_ms: 0,
            last_keepalive_sent_ms: 0,
            stats: SessionStats::default(),
        }
    }

    pub fn abr(&self) -> &AbrController {
        &self.abr
    }

    pub fn abr_mut(&mut self) -> &mut AbrController {
        &mut self.abr
    }

    pub fn scheduler(&self) -> &PriorityScheduler {
        &self.scheduler
    }

    pub fn current_rtt_ms(&self) -> u16 {
        self.loss_tracker.rtt_ms
    }

    pub fn cipher_suite(&self) -> CipherSuite {
        self.crypto.cipher_suite()
    }

    pub fn video_mtu(&self) -> usize {
        self.video_mtu
    }

    pub fn video_shard_len(&self) -> usize {
        self.video_mtu
            .saturating_sub(HEADER_LEN + AEAD_TAG_LEN)
            .clamp(512, MAX_UDP_PACKET_LEN - HEADER_LEN - AEAD_TAG_LEN)
    }

    /// Sends a P0 capability or viewport/stream DisplayConfig control message.
    pub fn send_display_config(&mut self, msg: &DisplayConfigMsg, now_ms: u64) -> Result<()> {
        let sealed = self.control_packet(MsgType::DisplayConfig, PacketFlags::NONE, msg.encode(), now_ms)?;
        self.scheduler.push_p0(sealed);
        Ok(())
    }

    /// Sends a padded PMTUD probe datagram of exact wire length `target_mtu` (e.g., 1440B on LAN/P2P).
    pub fn probe_mtu(&mut self, target_mtu: u16, now_ms: u64) -> Result<()> {
        let probe_id = self.next_mtu_probe_id;
        self.next_mtu_probe_id = self.next_mtu_probe_id.wrapping_add(1).max(1);
        let probe = MtuProbePacket {
            probe_id,
            target_mtu,
            is_pong: false,
        };
        let sealed = self.control_packet(MsgType::MtuProbe, PacketFlags::NONE, probe.encode(), now_ms)?;
        self.scheduler.push_p0(sealed);
        Ok(())
    }

    /// Allocates a new logical picture ID for multi-slice sub-frame streaming.
    pub fn next_slice_picture_id(&mut self) -> u32 {
        let id = self.next_slice_picture_id;
        self.next_slice_picture_id = self.next_slice_picture_id.wrapping_add(1).max(1);
        id
    }

    /// Transmits a single sub-frame video slice with independent per-slice Striped SIMD RS-FEC
    /// (`PacketFlags::SLICE_MODE`) so the first band hits the wire immediately without waiting for
    /// later slices and packet loss stays localized to 1/N of the frame.
    pub fn send_video_slice(
        &mut self,
        slice: &VideoSlicePayload,
        mut flags: PacketFlags,
        now_ms: u64,
    ) -> Result<u32> {
        flags = flags.with(PacketFlags::SLICE_MODE);
        if slice.frame.ltr_mark_id != 0 {
            flags = flags.with(PacketFlags::LTR_MARK);
        }
        let frame_id = self.next_video_frame_id;
        self.next_video_frame_id = self.next_video_frame_id.wrapping_add(1).max(1);

        let encoded = slice.encode()?;
        let fec_ratio = self.abr.current_fec_ratio();
        let shards = fragment_frame_with_mtu(
            self.crypto.session_id(),
            frame_id,
            flags,
            (now_ms & 0xFFFF) as u16,
            &encoded,
            fec_ratio,
            self.video_shard_len(),
        )?;

        let is_kf = flags.is_keyframe();
        for pkt in shards {
            if pkt.header.msg_type == MsgType::VideoData {
                self.retransmit_cache.insert_data_shard(
                    frame_id,
                    pkt.header.frag_idx,
                    pkt.header.frag_cnt,
                    pkt.clone(),
                    now_ms,
                );
            }
            self.scheduler.push_p1_video(frame_id, is_kf, pkt);
        }
        self.stats.video_slices_sent += 1;
        if slice.slice_idx + 1 == slice.slice_count {
            self.stats.video_frames_sent += 1;
        }
        Ok(frame_id)
    }

    /// Fragments, applies Striped SIMD RS-FEC, encrypts, caches for NACK, and queues a video frame on P1.
    pub fn send_video_frame(
        &mut self,
        frame: &VideoFramePayload,
        mut flags: PacketFlags,
        now_ms: u64,
    ) -> Result<u32> {
        if frame.ltr_mark_id != 0 {
            flags = flags.with(PacketFlags::LTR_MARK);
        }
        let frame_id = self.next_video_frame_id;
        self.next_video_frame_id = self.next_video_frame_id.wrapping_add(1).max(1);

        let encoded = frame.encode()?;
        let fec_ratio = self.abr.current_fec_ratio();
        let shards = fragment_frame_with_mtu(
            self.crypto.session_id(),
            frame_id,
            flags,
            (now_ms & 0xFFFF) as u16,
            &encoded,
            fec_ratio,
            self.video_shard_len(),
        )?;

        let is_kf = flags.is_keyframe();
        for pkt in shards {
            if pkt.header.msg_type == MsgType::VideoData {
                self.retransmit_cache.insert_data_shard(
                    frame_id,
                    pkt.header.frag_idx,
                    pkt.header.frag_cnt,
                    pkt.clone(),
                    now_ms,
                );
            }
            self.scheduler.push_p1_video(frame_id, is_kf, pkt);
        }
        self.stats.video_frames_sent += 1;
        Ok(frame_id)
    }

    /// Enqueues a P0 interactive input event (automatically coalescing rapid relative mouse deltas).
    pub fn enqueue_input(&mut self, event: InputEvent) {
        self.scheduler.push_input(event);
    }

    /// Enqueues a P0 hardware cursor shape/visibility update.
    pub fn enqueue_cursor(&mut self, cursor: &CursorUpdate, now_ms: u64) -> Result<()> {
        let mut flags = PacketFlags::NONE;
        if cursor.image.is_some() {
            flags = flags.with(PacketFlags::COMPRESSED);
        }
        let sealed = self.control_packet(MsgType::CursorUpdate, flags, cursor.encode(), now_ms)?;
        self.scheduler.push_p0(sealed);
        Ok(())
    }

    /// Enqueues a compressed clipboard payload with automatic MTU chunking & ACK/NACK reliability.
    /// Small clipboards (<= 4 KB compressed) ride P0 so immediate copy->paste has minimal latency;
    /// larger payloads use P2 bulk priority so they never stall interactive input or video.
    pub fn enqueue_clipboard(&mut self, clip: &ClipboardPayload, now_ms: u64) -> Result<()> {
        let encoded = clip.encode();
        let total_chunks = encoded.len().div_ceil(MAX_CLIPBOARD_CHUNK_LEN).max(1);
        if total_chunks > MAX_CLIPBOARD_CHUNKS {
            return Err(ProtocolError::PayloadTooLarge {
                actual: encoded.len(),
                max: MAX_CLIPBOARD_CHUNK_LEN * MAX_CLIPBOARD_CHUNKS,
            }
            .into());
        }

        let transfer_id = self.next_clipboard_id;
        self.next_clipboard_id = self.next_clipboard_id.wrapping_add(1).max(1);
        let use_p0 = total_chunks <= SMALL_CLIPBOARD_P0_CHUNKS;

        let mut sealed_chunks = Vec::with_capacity(total_chunks);
        for (idx, chunk) in encoded.chunks(MAX_CLIPBOARD_CHUNK_LEN).enumerate() {
            let pkt = WirePacket::new(
                PacketHeader::new(
                    MsgType::Clipboard,
                    PacketFlags::NONE.with(PacketFlags::COMPRESSED),
                    self.crypto.session_id(),
                    transfer_id,
                    idx as u16,
                    total_chunks as u16,
                    (now_ms & 0xFFFF) as u16,
                ),
                Bytes::copy_from_slice(chunk),
            );
            if use_p0 {
                self.scheduler.push_p0(pkt.clone());
            } else {
                self.scheduler.push_p2_bulk(pkt.clone());
            }
            sealed_chunks.push(pkt);
        }

        self.outbound_clipboard = Some(OutboundClipboard {
            transfer_id,
            chunks: sealed_chunks,
            last_tx_ms: now_ms,
            retries: 0,
            use_p0,
        });
        Ok(())
    }

    /// Pops one item from the scheduler and seals it with the next transport sequence and send
    /// timestamp. Oversized individual packets are skipped rather than aborting a whole batch.
    fn pop_and_seal_one(&mut self, now_ms: u64) -> Result<Option<(Priority, Bytes)>> {
        while let Some((prio, item)) = self.scheduler.pop_next() {
            let mut packet = match item {
                OutboundItem::Packet(p) => p,
                OutboundItem::Input(ev) => {
                    self.stats.input_events_sent += 1;
                    self.control_packet(MsgType::InputEvent, PacketFlags::NONE, ev.encode(), now_ms)?
                }
            };
            packet.header.time_delta_ms = (now_ms & 0xFFFF) as u16;
            match self.crypto.seal(&packet) {
                Ok(datagram) => {
                    self.stats.bytes_sent += datagram.len() as u64;
                    return Ok(Some((prio, datagram)));
                }
                Err(ProtocolError::PayloadTooLarge { actual, max }) => {
                    tracing::warn!(
                        msg_type = ?packet.header.msg_type,
                        actual,
                        max,
                        "dropped oversized outbound packet instead of aborting batch"
                    );
                }
                Err(e) => return Err(e.into()),
            }
        }
        Ok(None)
    }

    /// Drains up to `max_packets` outbound encrypted UDP datagrams strictly in P0 -> P1 -> P2 order.
    /// Packets are sealed here, at send time: each gets the next transport sequence and the
    /// current send timestamp (`time_delta_ms`) for one-way delay measurement.
    pub fn drain_outbound(&mut self, max_packets: usize, now_ms: u64) -> Result<Vec<(Priority, Bytes)>> {
        let mut out = Vec::with_capacity(max_packets.min(64));
        while out.len() < max_packets {
            let Some(sealed) = self.pop_and_seal_one(now_ms)? else {
                break;
            };
            out.push(sealed);
        }
        Ok(out)
    }

    /// Like [`drain_outbound`](Self::drain_outbound), but media (P1/P2) only leaves while the
    /// pacer has budget. Control packets (P0) always go out immediately and consume budget.
    /// `frame_interval` bounds how long the queued frame may take to drain.
    pub fn drain_outbound_paced(
        &mut self,
        pacer: &mut Pacer,
        frame_interval: std::time::Duration,
        now_ms: u64,
        now_us: u64,
    ) -> Result<Vec<(Priority, Bytes)>> {
        pacer.update(
            self.abr.current_bps(),
            self.scheduler.queued_media_bytes(),
            frame_interval,
        );
        pacer.refill(now_us);
        let mut out = Vec::new();
        while let Some(prio) = self.scheduler.next_priority() {
            if prio != Priority::P0Control && !pacer.can_send() {
                break;
            }
            let Some((p, d)) = self.pop_and_seal_one(now_ms)? else {
                break;
            };
            pacer.consume(d.len());
            out.push((p, d));
        }
        pacer.on_drained(self.scheduler.queued_media_bytes());
        Ok(out)
    }

    /// True if paced media is still waiting to be sent.
    pub fn has_queued_media(&self) -> bool {
        self.scheduler.p1_len() + self.scheduler.p2_len() > 0
    }

    /// Zero-allocation in-place receive path: decrypts directly inside the socket read buffer.
    pub fn on_datagram_in_place(&mut self, raw: &mut [u8], now_ms: u64) -> Result<Vec<SessionEvent>> {
        let raw_len = raw.len();
        self.stats.bytes_received += raw_len as u64;
        let (header, pt_len) = self.crypto.open_in_place(raw)?;
        self.loss_tracker.record_seq(self.crypto.last_rx_seq());
        let payload = Bytes::copy_from_slice(&raw[HEADER_LEN..HEADER_LEN + pt_len]);
        self.handle_opened_packet(WirePacket::new(header, payload), raw_len, now_ms)
    }

    /// Processes an incoming encrypted UDP datagram (authenticates, decrypts, updates telemetry, emits events).
    pub fn on_datagram(&mut self, raw: &[u8], now_ms: u64) -> Result<Vec<SessionEvent>> {
        let raw_len = raw.len();
        self.stats.bytes_received += raw_len as u64;
        let pkt = self.crypto.open(raw)?;
        self.loss_tracker.record_seq(self.crypto.last_rx_seq());
        self.handle_opened_packet(pkt, raw_len, now_ms)
    }

    fn handle_opened_packet(
        &mut self,
        pkt: WirePacket,
        raw_len: usize,
        now_ms: u64,
    ) -> Result<Vec<SessionEvent>> {
        let h = pkt.header;
        let mut events = Vec::new();

        match h.msg_type {
            MsgType::VideoData | MsgType::VideoFec => {
                self.loss_tracker
                    .record_received_packet(raw_len, h.time_delta_ms, now_ms);
                let delivered = self.video_rx.on_packet(&pkt, now_ms)?;
                self.emit_video(delivered, &mut events);
                self.flush_video_rx_state(now_ms)?;
            }
            MsgType::InputEvent => {
                let ev = InputEvent::decode(&pkt.payload)?;
                self.stats.input_events_received += 1;
                events.push(SessionEvent::Input(ev));
            }
            MsgType::CursorUpdate => {
                let cur = CursorUpdate::decode(pkt.payload)?;
                events.push(SessionEvent::Cursor(cur));
            }
            MsgType::DisplayConfig => {
                let cfg = DisplayConfigMsg::decode(&pkt.payload)?;
                events.push(SessionEvent::DisplayConfig(cfg));
            }
            MsgType::MtuProbe => {
                let probe = MtuProbePacket::decode(&pkt.payload)?;
                if probe.is_pong {
                    let target = (probe.target_mtu as usize).clamp(DEFAULT_UDP_PACKET_LEN, MAX_UDP_PACKET_LEN);
                    if target > self.video_mtu {
                        self.video_mtu = target;
                        events.push(SessionEvent::MtuUpdated(target));
                    }
                } else {
                    let pong = MtuProbePacket {
                        probe_id: probe.probe_id,
                        target_mtu: probe.target_mtu,
                        is_pong: true,
                    };
                    let sealed = self.control_packet(
                        MsgType::MtuProbe,
                        PacketFlags::NONE,
                        pong.encode(),
                        now_ms,
                    )?;
                    self.scheduler.push_p0(sealed);
                }
            }
            MsgType::Clipboard => {
                let transfer_id = h.frame_id;
                let idx = h.frag_idx as usize;
                let total = h.frag_cnt as usize;
                if total == 0 || total > MAX_CLIPBOARD_CHUNKS || idx >= total {
                    return Err(ProtocolError::InvalidField("clipboard_chunk_bounds").into());
                }
                if transfer_id <= self.last_completed_clipboard_id {
                    let ack = ClipboardAckPacket {
                        transfer_id,
                        missing_indices: Vec::new(),
                    };
                    let sealed = self.control_packet(
                        MsgType::ClipboardAck,
                        PacketFlags::NONE,
                        ack.encode(),
                        now_ms,
                    )?;
                    self.scheduler.push_p0(sealed);
                } else if total == 1 {
                    let clip = ClipboardPayload::decode(pkt.payload)?;
                    self.last_completed_clipboard_id = transfer_id;
                    if self
                        .inbound_clipboard
                        .as_ref()
                        .is_some_and(|cur| cur.transfer_id <= transfer_id)
                    {
                        self.inbound_clipboard = None;
                    }
                    events.push(SessionEvent::Clipboard(clip));
                    let ack = ClipboardAckPacket {
                        transfer_id,
                        missing_indices: Vec::new(),
                    };
                    let sealed = self.control_packet(
                        MsgType::ClipboardAck,
                        PacketFlags::NONE,
                        ack.encode(),
                        now_ms,
                    )?;
                    self.scheduler.push_p0(sealed);
                } else {
                    let should_replace = self
                        .inbound_clipboard
                        .as_ref()
                        .is_none_or(|cur| transfer_id > cur.transfer_id);
                    if should_replace {
                        self.inbound_clipboard = Some(InboundClipboard {
                            transfer_id,
                            total_chunks: total,
                            chunks: HashMap::with_capacity(total.min(64)),
                            first_seen_ms: now_ms,
                            last_nack_ms: now_ms,
                        });
                    }
                    let mut completed_bytes: Option<Bytes> = None;
                    if let Some(inb) = self.inbound_clipboard.as_mut() {
                        if inb.transfer_id == transfer_id && inb.total_chunks == total {
                            inb.chunks.entry(idx).or_insert(pkt.payload);
                            if inb.chunks.len() == inb.total_chunks {
                                let total_bytes: usize =
                                    inb.chunks.values().map(Bytes::len).sum();
                                let mut joined = BytesMut::with_capacity(total_bytes);
                                for i in 0..inb.total_chunks {
                                    if let Some(chunk) = inb.chunks.get(&i) {
                                        joined.extend_from_slice(chunk);
                                    }
                                }
                                completed_bytes = Some(joined.freeze());
                            }
                        }
                    }
                    if let Some(raw_clip) = completed_bytes {
                        self.inbound_clipboard = None;
                        self.last_completed_clipboard_id = transfer_id;
                        let clip = ClipboardPayload::decode(raw_clip)?;
                        events.push(SessionEvent::Clipboard(clip));
                        let ack = ClipboardAckPacket {
                            transfer_id,
                            missing_indices: Vec::new(),
                        };
                        let sealed = self.control_packet(
                            MsgType::ClipboardAck,
                            PacketFlags::NONE,
                            ack.encode(),
                            now_ms,
                        )?;
                        self.scheduler.push_p0(sealed);
                    }
                }
            }
            MsgType::ClipboardAck => {
                let ack = ClipboardAckPacket::decode(&pkt.payload)?;
                if let Some(out) = self.outbound_clipboard.as_mut() {
                    if out.transfer_id == ack.transfer_id {
                        if ack.missing_indices.is_empty() {
                            self.outbound_clipboard = None;
                        } else {
                            let use_p0 = out.use_p0 || ack.missing_indices.len() <= 8;
                            for idx in ack.missing_indices {
                                if let Some(datagram) = out.chunks.get(idx as usize) {
                                    if use_p0 {
                                        self.scheduler.push_p0(datagram.clone());
                                    } else {
                                        self.scheduler.push_p2_bulk(datagram.clone());
                                    }
                                }
                            }
                            out.last_tx_ms = now_ms;
                        }
                    }
                }
            }
            MsgType::Nack => {
                let nack = NackPacket::decode(&pkt.payload)?;
                let retransmits = self.retransmit_cache.lookup_nack(&nack, now_ms);
                for cached_datagram in retransmits {
                    // Retransmissions go on P0 so missing shards complete the frame within 1 RTT.
                    self.scheduler.push_p0(cached_datagram);
                    self.stats.nack_retransmits_sent += 1;
                }
            }
            MsgType::Feedback => {
                let fb = FeedbackPacket::decode(&pkt.payload)?;
                // RTT from the timestamp echo: our own send time, minus the peer's hold time.
                if fb.echo_ts_ms != 0 {
                    let elapsed = (now_ms as u32).wrapping_sub(fb.echo_ts_ms);
                    let delay = fb.echo_delay_ms as u32;
                    if elapsed < 10_000 {
                        if elapsed >= delay {
                            self.on_rtt_sample((elapsed - delay) as u16);
                            events.push(SessionEvent::RttUpdated(self.loss_tracker.rtt_ms));
                        } else if delay - elapsed <= 2 {
                            // Sub-ms LAN rounding can make peer hold time look 1-2ms longer than
                            // elapsed; clamp to 0ms (smoothed floor is 1ms) instead of dropping it.
                            self.on_rtt_sample(0);
                            events.push(SessionEvent::RttUpdated(self.loss_tracker.rtt_ms));
                        }
                    }
                }
                self.last_peer_feedback = Some((fb.send_ts_ms, now_ms));
                self.abr.on_feedback(&fb, now_ms);
                events.push(SessionEvent::FeedbackReceived(fb));
            }
            MsgType::KeyframeReq => {
                let req = KeyframeReq::decode(&pkt.payload)?;
                events.push(SessionEvent::KeyframeRequested(req));
            }
            MsgType::Keepalive => {
                let ka = KeepalivePacket::decode(&pkt.payload)?;
                if ka.is_pong {
                    let rtt = now_ms.saturating_sub(ka.timestamp_ms).min(u16::MAX as u64) as u16;
                    self.on_rtt_sample(rtt);
                    events.push(SessionEvent::RttUpdated(self.loss_tracker.rtt_ms));
                } else {
                    let pong = KeepalivePacket {
                        timestamp_ms: ka.timestamp_ms,
                        is_pong: true,
                    };
                    let sealed =
                        self.control_packet(MsgType::Keepalive, PacketFlags::NONE, pong.encode(), now_ms)?;
                    self.scheduler.push_p0(sealed);
                }
            }
            _ => {}
        }

        Ok(events)
    }

    /// Periodic maintenance tick (call every ~10ms):
    /// 1. Declares frames lost once they miss the reassembly deadline (or never arrive), drops the
    ///    frames depending on them and requests a keyframe (retried until one is delivered);
    /// 2. Emits RTT-paced selective NACKs (whole-frame NACKs for frames never seen);
    /// 3. Emits periodic 50ms congestion Feedback packets;
    /// 4. Emits 15s NAT Keepalive probes.
    ///
    /// Frames that become decodable during the tick (a keyframe queued behind a lost frame) are
    /// returned as `SessionEvent::VideoFrame`.
    pub fn tick(&mut self, now_ms: u64) -> Result<Vec<SessionEvent>> {
        self.retransmit_cache.evict_expired(now_ms);
        let mut events = Vec::new();

        // 1. Zero head-of-line blocking: give up on frames past the deadline and resync on a keyframe.
        let delivered = self.video_rx.poll(now_ms);
        self.emit_video(delivered, &mut events);
        self.flush_video_rx_state(now_ms)?;
        if let Some(since) = self.video_rx.awaiting_keyframe_since() {
            let retry_ms = ((self.loss_tracker.rtt_ms as u64) * 3).max(400);
            let last = self.last_keyframe_req_ms.unwrap_or(0).max(since);
            if now_ms.saturating_sub(last) >= retry_ms {
                self.send_keyframe_req(now_ms)?;
            }
        }

        // 2. Selective NACK (chunked <= 512 indices/packet so giant 4K NACKs stay MTU-safe).
        for (frame_id, missing) in self.video_rx.nack_candidates(now_ms) {
            if !self.loss_tracker.should_send_nack(frame_id, now_ms) {
                continue;
            }
            if missing.is_empty() {
                // Whole-frame request: not a single packet of this frame arrived.
                self.push_nack(frame_id, Vec::new(), now_ms)?;
                continue;
            }
            for chunk in missing.chunks(512) {
                self.push_nack(frame_id, chunk.to_vec(), now_ms)?;
            }
        }

        // 3. Send congestion + LTR feedback every 50ms.
        if now_ms.saturating_sub(self.last_feedback_sent_ms) >= 50 {
            self.last_feedback_sent_ms = now_ms;
            self.loss_tracker.decay_idle(now_ms);
            let (echo_ts_ms, echo_delay_ms) = match self.last_peer_feedback {
                Some((ts, rx_at)) if ts != 0 && now_ms.saturating_sub(rx_at) < u16::MAX as u64 => {
                    (ts, now_ms.saturating_sub(rx_at) as u16)
                }
                _ => (0, 0),
            };
            let fb = FeedbackPacket {
                rtt_ms: self.loss_tracker.rtt_ms,
                delay_gradient_ms: self.loss_tracker.delay_gradient_ms(),
                loss_permille: self.loss_tracker.loss_permille(now_ms),
                recv_bps: self.loss_tracker.recv_bps(now_ms),
                acked_ltr_id: self.loss_tracker.confirmed_ltr_id,
                acked_frame_id: self.loss_tracker.last_acked_frame_id,
                // 0 means "no timestamp" in echoes.
                send_ts_ms: (now_ms as u32).max(1),
                echo_ts_ms,
                echo_delay_ms,
            };
            let sealed =
                self.control_packet(MsgType::Feedback, PacketFlags::NONE, fb.encode(), now_ms)?;
            self.scheduler.push_p0(sealed);
        }

        // 4. Send 15-second NAT keepalive ping (keeps UDP NAT mapping alive even at 0 video fps).
        if now_ms.saturating_sub(self.last_keepalive_sent_ms) >= 15_000 {
            self.last_keepalive_sent_ms = now_ms;
            let ping = KeepalivePacket {
                timestamp_ms: now_ms,
                is_pong: false,
            };
            let sealed =
                self.control_packet(MsgType::Keepalive, PacketFlags::NONE, ping.encode(), now_ms)?;
            self.scheduler.push_p0(sealed);
        }

        // 5. Reliable clipboard reassembly NACK & sender timeout retransmission.
        if let Some(inb) = self.inbound_clipboard.as_mut() {
            if now_ms.saturating_sub(inb.first_seen_ms) >= CLIPBOARD_RECV_TIMEOUT_MS {
                self.inbound_clipboard = None;
            } else if now_ms.saturating_sub(inb.last_nack_ms) >= CLIPBOARD_NACK_INTERVAL_MS {
                let mut missing = Vec::new();
                for i in 0..inb.total_chunks {
                    if !inb.chunks.contains_key(&i) {
                        missing.push(i as u16);
                        if missing.len() >= 64 {
                            break;
                        }
                    }
                }
                if !missing.is_empty() {
                    let transfer_id = inb.transfer_id;
                    inb.last_nack_ms = now_ms;
                    let ack = ClipboardAckPacket {
                        transfer_id,
                        missing_indices: missing,
                    };
                    let sealed = self.control_packet(
                        MsgType::ClipboardAck,
                        PacketFlags::NONE,
                        ack.encode(),
                        now_ms,
                    )?;
                    self.scheduler.push_p0(sealed);
                }
            }
        }

        if let Some(out) = self.outbound_clipboard.as_mut() {
            let retry_ms = ((self.loss_tracker.rtt_ms as u64) * 2).clamp(150, 600);
            if now_ms.saturating_sub(out.last_tx_ms) >= retry_ms {
                if out.retries >= CLIPBOARD_MAX_RETRIES {
                    self.outbound_clipboard = None;
                } else {
                    out.retries += 1;
                    out.last_tx_ms = now_ms;
                    if out.chunks.len() <= 8 {
                        for chunk in &out.chunks {
                            if out.use_p0 {
                                self.scheduler.push_p0(chunk.clone());
                            } else {
                                self.scheduler.push_p2_bulk(chunk.clone());
                            }
                        }
                    } else if let Some(first) = out.chunks.first() {
                        // Probe receiver with chunk 0 to prompt a selective missing-chunk NACK.
                        self.scheduler.push_p0(first.clone());
                    }
                }
            }
        }

        Ok(events)
    }

    /// Asks the sender for a keyframe and drops every frame until one arrives. Call this when the
    /// local decoder failed or a compressed frame could not be handed to it.
    pub fn request_keyframe(&mut self, now_ms: u64) -> Result<()> {
        self.video_rx.force_resync(now_ms);
        let _ = self.video_rx.take_loss_pending();
        self.loss_tracker.confirmed_ltr_id = self.video_rx.confirmed_ltr();
        self.stats.video_frames_discarded = self.video_rx.counters.frames_discarded;
        // Never suppress upgrading a recent LTR refresh request to a mandatory IDR (`preferred_ltr_id == 0`).
        let recently_idr = self.last_keyframe_req_ltr == Some(0)
            && self
                .last_keyframe_req_ms
                .is_some_and(|t| now_ms.saturating_sub(t) < 100);
        if !recently_idr {
            self.send_keyframe_req(now_ms)?;
        }
        Ok(())
    }

    fn on_rtt_sample(&mut self, rtt_ms: u16) {
        self.loss_tracker.update_rtt(rtt_ms);
        // Give NACK retransmits time to arrive (about 2 RTTs plus jitter) before declaring loss.
        let adaptive_wait = ((self.loss_tracker.rtt_ms as u64) * 5).clamp(100, 260);
        self.video_rx.set_max_wait_ms(adaptive_wait);
    }

    fn emit_video(&mut self, delivered: Vec<DeliveredFrame>, events: &mut Vec<SessionEvent>) {
        for d in delivered {
            self.stats.video_frames_received += 1;
            if d.flags.has(PacketFlags::SLICE_MODE) {
                self.stats.video_slices_received += d.slice_count as u64;
            }
            if d.recovered_via_fec {
                self.stats.video_frames_fec_recovered += 1;
            }
            self.loss_tracker.last_acked_frame_id = d.frame_id;
            events.push(SessionEvent::VideoFrame {
                frame_id: d.frame_id,
                flags: d.flags,
                recovered_via_fec: d.recovered_via_fec,
                receive_ms: d.receive_ms,
                frame: d.frame,
            });
        }
    }

    /// Syncs receiver counters into stats and sends a keyframe request right away if the decode
    /// chain just broke.
    fn flush_video_rx_state(&mut self, now_ms: u64) -> Result<()> {
        self.loss_tracker.confirmed_ltr_id = self.video_rx.confirmed_ltr();
        self.stats.video_frames_dropped_timeout = self.video_rx.counters.frames_lost;
        self.stats.video_frames_discarded = self.video_rx.counters.frames_discarded;
        if self.video_rx.take_loss_pending() {
            self.send_keyframe_req(now_ms)?;
        }
        Ok(())
    }

    /// Requests a resync point: an LTR refresh from `preferred_ltr_id` if the decoder still holds
    /// that LTR, otherwise (`preferred_ltr_id == 0`) an IDR.
    fn send_keyframe_req(&mut self, now_ms: u64) -> Result<()> {
        self.loss_tracker.confirmed_ltr_id = self.video_rx.confirmed_ltr();
        let req = KeyframeReq {
            preferred_ltr_id: self.video_rx.recovery_ltr(),
        };
        let sealed =
            self.control_packet(MsgType::KeyframeReq, PacketFlags::NONE, req.encode(), now_ms)?;
        self.scheduler.push_p0(sealed);
        self.last_keyframe_req_ms = Some(now_ms);
        self.last_keyframe_req_ltr = Some(req.preferred_ltr_id);
        self.stats.keyframe_requests_sent += 1;
        Ok(())
    }

    fn push_nack(&mut self, frame_id: u32, missing_indices: Vec<u16>, now_ms: u64) -> Result<()> {
        let nack = NackPacket {
            frame_id,
            missing_indices,
        };
        let sealed = self.control_packet(MsgType::Nack, PacketFlags::NONE, nack.encode(), now_ms)?;
        self.scheduler.push_p0(sealed);
        self.stats.nack_packets_sent += 1;
        Ok(())
    }

    /// Builds a plaintext control packet; it is sealed when it leaves the outbound queue.
    fn control_packet(
        &mut self,
        msg_type: MsgType,
        flags: PacketFlags,
        payload: Bytes,
        now_ms: u64,
    ) -> Result<WirePacket> {
        if payload.len() > MAX_PLAINTEXT_PAYLOAD_LEN {
            return Err(ProtocolError::PayloadTooLarge {
                actual: payload.len(),
                max: MAX_PLAINTEXT_PAYLOAD_LEN,
            }
            .into());
        }
        let seq = self.next_control_seq;
        self.next_control_seq = self.next_control_seq.wrapping_add(1).max(1);
        let pkt = WirePacket::new(
            PacketHeader::new(
                msg_type,
                flags,
                self.crypto.session_id(),
                seq,
                0,
                1,
                (now_ms & 0xFFFF) as u16,
            ),
            payload,
        );
        Ok(pkt)
    }
}
