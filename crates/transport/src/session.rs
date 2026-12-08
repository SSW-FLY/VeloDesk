use std::collections::HashMap;

use bytes::{Bytes, BytesMut};
use velodesk_protocol::{
    fragment_frame, ClipboardAckPacket, ClipboardPayload, CursorUpdate, FeedbackPacket,
    FrameReassembler, InputEvent, KeepalivePacket, KeyframeReq, MsgType, NackPacket, PacketFlags,
    PacketHeader, ProtocolError, ReassembledFrame, SessionCrypto, VideoFramePayload, WirePacket,
};

use crate::abr::{AbrConfig, AbrController};
use crate::error::Result;
use crate::nack::{LossTracker, RetransmitCache};
use crate::scheduler::{OutboundItem, Priority, PriorityScheduler};

const MAX_CLIPBOARD_CHUNK_LEN: usize = 1024;
const MAX_CLIPBOARD_CHUNKS: usize = 2048;
const SMALL_CLIPBOARD_P0_CHUNKS: usize = 4;
const CLIPBOARD_RECV_TIMEOUT_MS: u64 = 5_000;
const CLIPBOARD_NACK_INTERVAL_MS: u64 = 80;
const CLIPBOARD_MAX_RETRIES: u8 = 8;

struct OutboundClipboard {
    transfer_id: u32,
    chunks: Vec<Bytes>,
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
        frame: VideoFramePayload,
    },
    Input(InputEvent),
    Cursor(CursorUpdate),
    Clipboard(ClipboardPayload),
    /// Receiver dropped an unrecoverable frame (> 80ms) and asks sender for LTR delta or IDR recovery.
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
    pub video_frames_fec_recovered: u64,
    pub video_frames_dropped_timeout: u64,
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
    reassembler: FrameReassembler,
    loss_tracker: LossTracker,
    abr: AbrController,
    next_video_frame_id: u32,
    next_control_seq: u32,
    next_clipboard_id: u32,
    outbound_clipboard: Option<OutboundClipboard>,
    inbound_clipboard: Option<InboundClipboard>,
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
            reassembler: FrameReassembler::new(100),
            loss_tracker: LossTracker::new(),
            abr: AbrController::new(abr_cfg),
            next_video_frame_id: 1,
            next_control_seq: 1,
            next_clipboard_id: 1,
            outbound_clipboard: None,
            inbound_clipboard: None,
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

    /// Fragments, applies adaptive RS-FEC, encrypts, caches for NACK, and queues a video frame on P1.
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
        let shards = fragment_frame(
            self.crypto.session_id(),
            frame_id,
            flags,
            (now_ms & 0xFFFF) as u16,
            &encoded,
            fec_ratio,
        )?;

        for pkt in shards {
            let frag_idx = pkt.header.frag_idx;
            let sealed = self.crypto.seal(&pkt)?;
            self.retransmit_cache
                .insert(frame_id, frag_idx, sealed.clone(), now_ms);
            self.scheduler.push_p1_media(sealed);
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
        let sealed = self.seal_control(MsgType::CursorUpdate, flags, cursor.encode(), now_ms)?;
        self.scheduler.push_p0_sealed(sealed);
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
            let sealed = self.crypto.seal(&pkt)?;
            if use_p0 {
                self.scheduler.push_p0_sealed(sealed.clone());
            } else {
                self.scheduler.push_p2_bulk(sealed.clone());
            }
            sealed_chunks.push(sealed);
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

    /// Drains up to `max_packets` outbound encrypted UDP datagrams strictly in P0 -> P1 -> P2 order.
    pub fn drain_outbound(&mut self, max_packets: usize, now_ms: u64) -> Result<Vec<(Priority, Bytes)>> {
        let mut out = Vec::with_capacity(max_packets.min(64));
        while out.len() < max_packets {
            let Some((prio, item)) = self.scheduler.pop_next() else {
                break;
            };
            let datagram = match item {
                OutboundItem::SealedDatagram(b) => b,
                OutboundItem::Input(ev) => {
                    self.stats.input_events_sent += 1;
                    self.seal_control(MsgType::InputEvent, PacketFlags::NONE, ev.encode(), now_ms)?
                }
            };
            self.stats.bytes_sent += datagram.len() as u64;
            out.push((prio, datagram));
        }
        Ok(out)
    }

    /// Processes an incoming encrypted UDP datagram (authenticates, decrypts, updates telemetry, emits events).
    pub fn on_datagram(&mut self, raw: &[u8], now_ms: u64) -> Result<Vec<SessionEvent>> {
        self.stats.bytes_received += raw.len() as u64;
        let pkt = self.crypto.open(raw)?;
        let h = pkt.header;
        let mut events = Vec::new();

        match h.msg_type {
            MsgType::VideoData | MsgType::VideoFec => {
                self.loss_tracker
                    .record_received_packet(raw.len(), h.time_delta_ms, now_ms);
                if let Some(ReassembledFrame {
                    frame_id,
                    flags,
                    data,
                    recovered_via_fec,
                    ..
                }) = self.reassembler.push(&pkt, now_ms)?
                {
                    let vf = VideoFramePayload::decode(data)?;
                    self.stats.video_frames_received += 1;
                    if recovered_via_fec {
                        self.stats.video_frames_fec_recovered += 1;
                    }
                    self.loss_tracker.last_acked_frame_id = frame_id;
                    if vf.ltr_mark_id != 0 {
                        self.loss_tracker.confirmed_ltr_id = vf.ltr_mark_id;
                    }
                    events.push(SessionEvent::VideoFrame {
                        frame_id,
                        flags,
                        recovered_via_fec,
                        frame: vf,
                    });
                }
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
                    let sealed = self.seal_control(
                        MsgType::ClipboardAck,
                        PacketFlags::NONE,
                        ack.encode(),
                        now_ms,
                    )?;
                    self.scheduler.push_p0_sealed(sealed);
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
                    let sealed = self.seal_control(
                        MsgType::ClipboardAck,
                        PacketFlags::NONE,
                        ack.encode(),
                        now_ms,
                    )?;
                    self.scheduler.push_p0_sealed(sealed);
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
                        let sealed = self.seal_control(
                            MsgType::ClipboardAck,
                            PacketFlags::NONE,
                            ack.encode(),
                            now_ms,
                        )?;
                        self.scheduler.push_p0_sealed(sealed);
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
                                        self.scheduler.push_p0_sealed(datagram.clone());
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
                    self.scheduler.push_p0_sealed(cached_datagram);
                    self.stats.nack_retransmits_sent += 1;
                }
            }
            MsgType::Feedback => {
                let fb = FeedbackPacket::decode(&pkt.payload)?;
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
                    self.loss_tracker.update_rtt(rtt);
                    // Adapt frame reassembly deadline to real RTT so NACK retransmits arrive in time on Relay!
                    let adaptive_wait = ((self.loss_tracker.rtt_ms as u64) * 5).clamp(100, 260);
                    self.reassembler.set_max_wait_ms(adaptive_wait);
                    events.push(SessionEvent::RttUpdated(self.loss_tracker.rtt_ms));
                } else {
                    let pong = KeepalivePacket {
                        timestamp_ms: ka.timestamp_ms,
                        is_pong: true,
                    };
                    let sealed =
                        self.seal_control(MsgType::Keepalive, PacketFlags::NONE, pong.encode(), now_ms)?;
                    self.scheduler.push_p0_sealed(sealed);
                }
            }
            _ => {}
        }

        Ok(events)
    }

    /// Periodic maintenance tick (call every ~10ms):
    /// 1. Expires incomplete video frames > 80ms and emits lightweight LTR recovery request;
    /// 2. Emits RTT-paced selective NACKs for incomplete frames with missing shards;
    /// 3. Emits periodic 50ms congestion Feedback packets;
    /// 4. Emits 15s NAT Keepalive probes.
    pub fn tick(&mut self, now_ms: u64) -> Result<()> {
        self.retransmit_cache.evict_expired(now_ms);

        // 1. Zero head-of-line blocking: drop timed-out incomplete frames & request LTR delta recovery.
        let dropped = self.reassembler.expire_stale(now_ms);
        if !dropped.is_empty() {
            self.stats.video_frames_dropped_timeout += dropped.len() as u64;
            self.loss_tracker
                .record_missing_shards((dropped.len() * 4) as u32, now_ms);
            let req = KeyframeReq {
                preferred_ltr_id: self.loss_tracker.confirmed_ltr_id,
            };
            let sealed =
                self.seal_control(MsgType::KeyframeReq, PacketFlags::NONE, req.encode(), now_ms)?;
            self.scheduler.push_p0_sealed(sealed);
        }

        // 2. Selective NACK for in-flight incomplete frames.
        for frame_id in self.reassembler.in_flight_frame_ids() {
            let missing = self.reassembler.missing_shards(frame_id);
            if !missing.is_empty() && self.loss_tracker.should_send_nack(frame_id, now_ms) {
                self.loss_tracker
                    .record_missing_shards(missing.len() as u32, now_ms);
                let nack = NackPacket {
                    frame_id,
                    missing_indices: missing,
                };
                let sealed =
                    self.seal_control(MsgType::Nack, PacketFlags::NONE, nack.encode(), now_ms)?;
                self.scheduler.push_p0_sealed(sealed);
                self.stats.nack_packets_sent += 1;
            }
        }

        // 3. Send congestion + LTR feedback every 50ms.
        if now_ms.saturating_sub(self.last_feedback_sent_ms) >= 50 {
            self.last_feedback_sent_ms = now_ms;
            self.loss_tracker.decay_idle(now_ms);
            let fb = FeedbackPacket {
                rtt_ms: self.loss_tracker.rtt_ms,
                delay_gradient_ms: self.loss_tracker.delay_gradient_ms(),
                loss_permille: self.loss_tracker.loss_permille(now_ms),
                recv_bps: self.loss_tracker.recv_bps(now_ms),
                acked_ltr_id: self.loss_tracker.confirmed_ltr_id,
                acked_frame_id: self.loss_tracker.last_acked_frame_id,
            };
            let sealed =
                self.seal_control(MsgType::Feedback, PacketFlags::NONE, fb.encode(), now_ms)?;
            self.scheduler.push_p0_sealed(sealed);
        }

        // 4. Send 15-second NAT keepalive ping (keeps UDP NAT mapping alive even at 0 video fps).
        if now_ms.saturating_sub(self.last_keepalive_sent_ms) >= 15_000 {
            self.last_keepalive_sent_ms = now_ms;
            let ping = KeepalivePacket {
                timestamp_ms: now_ms,
                is_pong: false,
            };
            let sealed =
                self.seal_control(MsgType::Keepalive, PacketFlags::NONE, ping.encode(), now_ms)?;
            self.scheduler.push_p0_sealed(sealed);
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
                    let sealed = self.seal_control(
                        MsgType::ClipboardAck,
                        PacketFlags::NONE,
                        ack.encode(),
                        now_ms,
                    )?;
                    self.scheduler.push_p0_sealed(sealed);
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
                                self.scheduler.push_p0_sealed(chunk.clone());
                            } else {
                                self.scheduler.push_p2_bulk(chunk.clone());
                            }
                        }
                    } else if let Some(first) = out.chunks.first() {
                        // Probe receiver with chunk 0 to prompt a selective missing-chunk NACK.
                        self.scheduler.push_p0_sealed(first.clone());
                    }
                }
            }
        }

        Ok(())
    }

    fn seal_control(
        &mut self,
        msg_type: MsgType,
        flags: PacketFlags,
        payload: Bytes,
        now_ms: u64,
    ) -> Result<Bytes> {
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
        Ok(self.crypto.seal(&pkt)?)
    }
}
