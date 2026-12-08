pub mod abr;
pub mod batch_io;
pub mod error;
pub mod nack;
pub mod nat;
pub mod pacer;
pub mod scheduler;
pub mod session;
pub mod socket;
mod video_rx;

#[cfg(test)]
mod feedback_tests;
#[cfg(test)]
mod loss_recovery_tests;

pub use abr::{AbrConfig, AbrController, FrameAction};
pub use error::{Result, TransportError};
pub use batch_io::{BatchSocket, RecvBatch};
pub use nack::{LossTracker, RetransmitCache};
pub use pacer::Pacer;
pub use nat::{
    build_stun_binding_request, build_stun_binding_response, discover_local_lan_candidate,
    discover_local_lan_candidates, parse_stun_binding_request, parse_stun_binding_response,
    race_udp_hole_punch, stun_discover_reflexive, SelectedRoute,
};
pub use scheduler::{OutboundItem, Priority, PriorityScheduler};
pub use session::{SessionEvent, SessionStats, VeloSession};
pub use socket::{
    bind_tuned_std_udp_socket, bind_tuned_udp_socket, bind_tuned_udp_socket_reuseport,
    DEFAULT_UDP_SOCKET_BUF_BYTES, HIGH_UDP_SOCKET_BUF_BYTES,
};

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use bytes::Bytes;
    use tokio::net::UdpSocket;
    use velodesk_protocol::{
        host_accept_handshake, CandidateKind, ChromaFormat, ClipboardPayload, DeviceIdentity,
        DirtyRect, FeedbackPacket, IceCandidate, InputEvent, PacketFlags, VideoCodec,
        VideoFramePayload, ViewerHandshake,
    };

    use super::*;

    fn tagged_packet(frame: u8, i: u8) -> velodesk_protocol::WirePacket {
        velodesk_protocol::WirePacket::new(
            velodesk_protocol::PacketHeader::new(
                velodesk_protocol::MsgType::VideoData,
                PacketFlags::NONE,
                0,
                frame as u32,
                i as u16,
                30,
                0,
            ),
            Bytes::from(vec![frame, i]),
        )
    }

    fn make_paired_sessions() -> (VeloSession, VeloSession) {
        let host_id = DeviceIdentity::generate();
        let host_pub = host_id.public_key_bytes();
        let session_id = 0x2026_0001;
        let (v_hs, init) = ViewerHandshake::start(session_id);
        let (resp, host_crypto) = host_accept_handshake(session_id, &host_id, &init).unwrap();
        let viewer_crypto = v_hs.finish(&resp, &host_pub).unwrap();
        (
            VeloSession::new(host_crypto, AbrConfig::default()),
            VeloSession::new(viewer_crypto, AbrConfig::default()),
        )
    }

    fn dummy_video_frame(size: usize, ltr_mark_id: u16) -> VideoFramePayload {
        VideoFramePayload {
            codec: VideoCodec::H265,
            chroma: ChromaFormat::Yuv420,
            width: 2560,
            height: 1440,
            ltr_mark_id,
            ltr_ref_id: 0,
            host_latency_us: 0,
            dirty_rects: vec![DirtyRect {
                x: 0,
                y: 0,
                width: 2560,
                height: 1440,
            }],
            bitstream: Bytes::from((0..size).map(|i| ((i * 31) % 251) as u8).collect::<Vec<_>>()),
        }
    }

    #[test]
    fn p0_control_preempts_p1_video_and_coalesces_mouse_moves() {
        let (mut host, mut viewer) = make_paired_sessions();

        // Queue a large 30KB video frame (~27 UDP shards on P1).
        let vf = dummy_video_frame(30_000, 1);
        host.send_video_frame(&vf, PacketFlags::NONE.with(PacketFlags::KEYFRAME), 100)
            .unwrap();
        assert!(host.scheduler().p1_len() > 20);

        // Queue 5 rapid relative mouse moves + 1 click on P0 (should coalesce into 1 move + 1 click!).
        for _ in 0..5 {
            host.enqueue_input(InputEvent::MouseMoveRel { dx: 3, dy: -2 });
        }
        host.enqueue_input(InputEvent::MouseButton {
            button: 1,
            pressed: true,
        });
        assert_eq!(host.scheduler().coalesced_mouse_moves, 4);
        assert_eq!(host.scheduler().p0_len(), 2);

        // Drain first 2 packets: BOTH must be P0 control, preempting all 27 queued P1 video shards!
        let batch = host.drain_outbound(2, 100).unwrap();
        assert_eq!(batch[0].0, Priority::P0Control);
        assert_eq!(batch[1].0, Priority::P0Control);

        let ev0 = viewer.on_datagram(&batch[0].1, 105).unwrap();
        assert_eq!(
            ev0,
            vec![SessionEvent::Input(InputEvent::MouseMoveRel {
                dx: 15,
                dy: -10
            })]
        );
        let ev1 = viewer.on_datagram(&batch[1].1, 105).unwrap();
        assert_eq!(
            ev1,
            vec![SessionEvent::Input(InputEvent::MouseButton {
                button: 1,
                pressed: true
            })]
        );
    }

    #[test]
    fn lossy_10_percent_network_recovers_via_fec_and_nack_without_deadlock() {
        let (mut host, mut viewer) = make_paired_sessions();

        // Step 1: Tell host there is ~5% loss so ABR automatically turns on 20% dynamic FEC!
        let fb = FeedbackPacket {
            rtt_ms: 25,
            delay_gradient_ms: 1,
            loss_permille: 50,
            recv_bps: 8_000_000,
            acked_ltr_id: 0,
            acked_frame_id: 0,
            ..Default::default()
        };
        host.abr_mut().on_feedback(&fb, 100);
        assert!(host.abr().current_fec_ratio() >= 0.20);

        // Step 2: Send 10 frames of 20KB each under deterministic 10% packet loss.
        // Because adaptive FEC is 20%, EVERY SINGLE FRAME must recover immediately with 0 NACK wait!
        let mut t = 200u64;
        for i in 1..=10u16 {
            let vf = dummy_video_frame(20_000, i);
            // The stream starts with a keyframe: receivers only deliver frames from a resync point.
            let flags = if i == 1 {
                PacketFlags::NONE.with(PacketFlags::KEYFRAME)
            } else {
                PacketFlags::NONE
            };
            host.send_video_frame(&vf, flags, t).unwrap();
            let packets = host.drain_outbound(200, t).unwrap();
            let mut got_frame = false;
            for (idx, (_, wire)) in packets.into_iter().enumerate() {
                // Drop every 10th packet (10% packet loss!).
                if idx % 10 == 2 {
                    continue;
                }
                for ev in viewer.on_datagram(&wire, t + 10).unwrap() {
                    if let SessionEvent::VideoFrame {
                        recovered_via_fec,
                        frame,
                        ..
                    } = ev
                    {
                        assert!(recovered_via_fec);
                        assert_eq!(frame.bitstream, vf.bitstream);
                        got_frame = true;
                    }
                }
            }
            assert!(got_frame, "frame {i} must recover instantaneously via FEC");
            t += 16;
        }
        assert_eq!(viewer.stats.video_frames_received, 10);
        assert_eq!(viewer.stats.video_frames_fec_recovered, 10);

        // Step 3: Now simulate heavy burst loss exceeding FEC (> 30% dropped) -> selective NACK recovers!
        let vf_burst = dummy_video_frame(15_000, 11);
        host.send_video_frame(&vf_burst, PacketFlags::NONE, t)
            .unwrap();
        let packets = host.drain_outbound(200, t).unwrap();
        // Drop first 6 shards (exceeding parity count).
        for (_, wire) in packets.into_iter().skip(6) {
            let _ = viewer.on_datagram(&wire, t + 10).unwrap();
        }
        assert_eq!(viewer.stats.video_frames_received, 10);

        // Viewer ticks -> generates selective NACK.
        viewer.tick(t + 25).unwrap();
        let viewer_out = viewer.drain_outbound(16, t + 25).unwrap();
        assert!(viewer.stats.nack_packets_sent >= 1);

        // Host receives NACK -> pulls exact encrypted shards from 200ms cache onto P0!
        for (_, wire) in viewer_out {
            let _ = host.on_datagram(&wire, t + 35).unwrap();
        }
        assert!(host.stats.nack_retransmits_sent >= 1);

        // Deliver retransmitted shards -> viewer completes frame!
        let retransmits = host.drain_outbound(32, t + 35).unwrap();
        let mut recovered_after_nack = false;
        for (_, wire) in retransmits {
            for ev in viewer.on_datagram(&wire, t + 45).unwrap() {
                if let SessionEvent::VideoFrame { frame, .. } = ev {
                    assert_eq!(frame.bitstream, vf_burst.bitstream);
                    recovered_after_nack = true;
                }
            }
        }
        assert!(
            recovered_after_nack,
            "selective NACK must recover burst-lost frame"
        );

        // Step 4: Simulate extreme outage (> 80ms timeout) -> drops stale frame & asks for LTR #11 recovery!
        let vf_lost = dummy_video_frame(15_000, 12);
        host.send_video_frame(&vf_lost, PacketFlags::NONE, t + 100)
            .unwrap();
        let packets = host.drain_outbound(200, t + 100).unwrap();
        // Deliver only 1 shard of the frame.
        let _ = viewer.on_datagram(&packets[0].1, t + 110).unwrap();

        // Advance time by 100ms (> 80ms budget) -> viewer drops stale frame & emits KeyframeReq(LTR #11)!
        viewer.tick(t + 220).unwrap();
        assert_eq!(viewer.stats.video_frames_dropped_timeout, 1);

        let mut got_ltr_req = false;
        for (_, wire) in viewer.drain_outbound(16, t + 220).unwrap() {
            for ev in host.on_datagram(&wire, t + 230).unwrap() {
                if let SessionEvent::KeyframeRequested(req) = ev {
                    assert_eq!(req.preferred_ltr_id, 11);
                    got_ltr_req = true;
                }
            }
        }
        assert!(got_ltr_req, "host must receive lightweight LTR recovery request");
    }

    #[test]
    fn abr_zero_idle_and_200ms_static_refinement_state_machine() {
        let mut abr = AbrController::new(AbrConfig::default());
        assert_eq!(abr.current_fec_ratio(), 0.0); // Zero waste on clean start!

        // Active typing (small dirty area < 3%) -> VFR drops to 30fps.
        let a1 = abr.decide_frame(true, 0.01, 1000);
        assert!(matches!(a1, FrameAction::EncodeNormal { target_fps: 30, .. }));

        // Fast scrolling (large dirty area 60%) -> snaps instantly to 60fps.
        let a2 = abr.decide_frame(true, 0.60, 1016);
        assert!(matches!(a2, FrameAction::EncodeNormal { target_fps: 60, .. }));

        // Static for 100ms -> skip sending.
        assert_eq!(abr.decide_frame(false, 0.0, 1116), FrameAction::Skip);

        // Static reaches 200ms -> emits ONE high-clarity refinement frame!
        assert!(matches!(
            abr.decide_frame(false, 0.0, 1220),
            FrameAction::EncodeRefinement { .. }
        ));

        // After refinement -> 0 kbps silence until screen changes again!
        assert_eq!(abr.decide_frame(false, 0.0, 1500), FrameAction::Skip);
        assert_eq!(abr.decide_frame(false, 0.0, 5000), FrameAction::Skip);
    }

    #[tokio::test]
    async fn stun_codec_and_dual_peer_udp_hole_punch_over_loopback() {
        // 1. Verify our minimal RFC 5389 STUN server + client roundtrip on real UDP socket!
        let stun_srv = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let stun_addr = stun_srv.local_addr().unwrap();
        let srv_task = tokio::spawn(async move {
            let mut buf = [0u8; 256];
            let (n, src) = stun_srv.recv_from(&mut buf).await.unwrap();
            let tx_id = parse_stun_binding_request(&buf[..n]).unwrap();
            let resp = build_stun_binding_response(&tx_id, src);
            stun_srv.send_to(&resp, src).await.unwrap();
        });

        let client_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mapped = stun_discover_reflexive(&client_sock, stun_addr, Duration::from_secs(1))
            .await
            .unwrap();
        assert_eq!(mapped, client_sock.local_addr().unwrap());
        srv_task.await.unwrap();

        // 2. Verify two peers simultaneously UDP hole-punching each other over reused sockets!
        let sock_a = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let sock_b = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let addr_a = sock_a.local_addr().unwrap();
        let addr_b = sock_b.local_addr().unwrap();
        let punch_key = [0x42u8; 32];
        let session_id = 777;

        let cands_for_a = vec![IceCandidate {
            kind: CandidateKind::StunReflexive,
            addr: addr_b,
            priority: 500,
        }];
        let cands_for_b = vec![IceCandidate {
            kind: CandidateKind::StunReflexive,
            addr: addr_a,
            priority: 500,
        }];

        let (route_a, route_b) = tokio::join!(
            race_udp_hole_punch(
                sock_a,
                session_id,
                punch_key,
                &cands_for_a,
                None,
                Duration::from_secs(1)
            ),
            race_udp_hole_punch(
                sock_b,
                session_id,
                punch_key,
                &cands_for_b,
                None,
                Duration::from_secs(1)
            )
        );
        let ra = route_a.unwrap();
        let rb = route_b.unwrap();
        assert_eq!(ra.peer_addr, addr_b);
        assert_eq!(rb.peer_addr, addr_a);
        assert_eq!(ra.kind, CandidateKind::StunReflexive);
    }

    #[test]
    fn vpn_safe_lan_candidate_discovery_skips_fake_ip_and_loopback() {
        let cands = discover_local_lan_candidates(54321);
        for c in &cands {
            assert_eq!(c.addr.port(), 54321);
            if let std::net::IpAddr::V4(v4) = c.addr.ip() {
                assert!(!v4.is_loopback());
                assert!(!v4.is_link_local());
                let o = v4.octets();
                assert!(
                    !(o[0] == 198 && (o[1] == 18 || o[1] == 19)),
                    "must filter proxy fake-IP TUN address {v4}"
                );
            }
        }
        println!("Discovered VPN-safe LAN candidates: {:?}", cands);
    }

    #[test]
    fn large_chunked_clipboard_recovers_dropped_chunks_via_ack_nack() {
        let (mut sender, mut receiver) = make_paired_sessions();

        // Generate ~30 KB of varied UTF-8 text (including Chinese) that compresses to > 10 UDP chunks.
        let mut big_text = String::new();
        for i in 0..800 {
            big_text.push_str(&format!(
                "Line {i:04}: 远程控制剪贴板同步测试 hash={:08x} payload={}\n",
                (i as u32).wrapping_mul(2654435761u32),
                (i * 97) % 10007
            ));
        }
        let clip = ClipboardPayload::from_utf8_text(&big_text).unwrap();
        assert!(clip.encode().len() > 5_000, "test payload should span multiple UDP chunks");

        sender.enqueue_clipboard(&clip, 100).unwrap();
        let initial = sender.drain_outbound(256, 100).unwrap();
        assert!(initial.len() > 5);

        // Drop chunks 1, 3, and the last chunk, and deliver the rest out of order!
        let last_idx = initial.len() - 1;
        let mut delivered = Vec::new();
        for (i, (_, wire)) in initial.into_iter().enumerate() {
            if i == 1 || i == 3 || i == last_idx {
                continue;
            }
            delivered.push(wire);
        }
        delivered.reverse();

        for wire in delivered {
            let evs = receiver.on_datagram(&wire, 110).unwrap();
            assert!(evs.is_empty(), "incomplete clipboard must not emit early");
        }

        // After 100ms tick, receiver requests missing chunks via ClipboardAck.
        receiver.tick(220).unwrap();
        let nacks = receiver.drain_outbound(16, 220).unwrap();
        assert!(!nacks.is_empty());
        for (_, wire) in nacks {
            let _ = sender.on_datagram(&wire, 230).unwrap();
        }

        // Sender retransmits exact missing chunks -> receiver completes & decodes exact text!
        let retransmits = sender.drain_outbound(32, 230).unwrap();
        assert!(retransmits.len() >= 3);
        let mut got_text = None;
        for (_, wire) in retransmits {
            for ev in receiver.on_datagram(&wire, 240).unwrap() {
                if let SessionEvent::Clipboard(c) = ev {
                    got_text = c.decode_utf8_text().unwrap();
                }
            }
        }
        assert_eq!(got_text.as_deref(), Some(big_text.as_str()));

        // Deliver receiver's completion ACK -> sender clears pending retransmit state.
        let complete_acks = receiver.drain_outbound(16, 240).unwrap();
        for (_, wire) in complete_acks {
            let _ = sender.on_datagram(&wire, 250).unwrap();
        }
        // Advancing time should not trigger any more clipboard retransmits.
        sender.tick(1000).unwrap();
        let extra = sender.drain_outbound(16, 1000).unwrap();
        assert!(
            extra.iter().all(|(p, _)| *p != Priority::P2Bulk),
            "no clipboard retries should remain after completion ACK"
        );
    }

    #[test]
    fn small_single_packet_clipboard_recovers_when_first_packet_drops() {
        let (mut sender, mut receiver) = make_paired_sessions();
        let clip = ClipboardPayload::from_utf8_text("你好 VeloDesk Mac <-> Windows!").unwrap();

        sender.enqueue_clipboard(&clip, 100).unwrap();
        let first_try = sender.drain_outbound(16, 100).unwrap();
        assert_eq!(first_try.len(), 1);
        assert_eq!(first_try[0].0, Priority::P0Control);
        // Simulate dropping the very first packet completely!

        // After retry timeout (200ms), sender retries automatically.
        sender.tick(350).unwrap();
        let retry = sender.drain_outbound(16, 350).unwrap();
        assert!(!retry.is_empty());

        let mut got_text = None;
        for (_, wire) in retry {
            for ev in receiver.on_datagram(&wire, 360).unwrap() {
                if let SessionEvent::Clipboard(c) = ev {
                    got_text = c.decode_utf8_text().unwrap();
                }
            }
        }
        assert_eq!(got_text.as_deref(), Some("你好 VeloDesk Mac <-> Windows!"));
    }

    #[test]
    fn intra_frame_shards_do_not_trigger_false_delay_gradient() {
        let mut tracker = LossTracker::new();
        // 30 shards of the SAME frame share sender_delta_ms=100, arriving spread across 30ms on Relay.
        for i in 0..30u64 {
            tracker.record_received_packet(1200, 100, 1000 + i);
        }
        assert_eq!(
            tracker.delay_gradient_ms(),
            0,
            "intra-frame shard arrival spread must never look like queueing congestion"
        );

        // Next frame sent 33ms later and arriving 33ms later -> still 0ms gradient.
        tracker.record_received_packet(1200, 133, 1033);
        assert_eq!(tracker.delay_gradient_ms(), 0);
    }

    #[test]
    fn abr_decrease_cooldown_prevents_snowball_crash_and_steps_fps() {
        let mut abr = AbrController::new(AbrConfig {
            min_bps: 1_200_000,
            max_bps: 12_000_000,
            initial_bps: 5_000_000,
            max_fps: 60,
            idle_refinement_delay_ms: 200,
        });
        let fb = FeedbackPacket {
            rtt_ms: 20,
            delay_gradient_ms: 20,
            loss_permille: 40,
            recv_bps: 3_000_000,
            acked_ltr_id: 0,
            acked_frame_id: 0,
            ..Default::default()
        };
        // Five rapid 50ms feedbacks within 250ms must only trigger ONE decrease step!
        for t in [100u64, 150, 200, 250, 300] {
            abr.on_feedback(&fb, t);
        }
        assert_eq!(abr.current_bps(), 4_000_000, "cooldown must prevent 50ms snowball crash");
        assert_eq!(abr.current_fps(), 30, "4 Mbps should run at 30fps for 2x bits per frame");
    }

    #[test]
    fn abr_does_not_inflate_on_static_desktop_and_distinguishes_random_loss_from_congestion() {
        let mut abr = AbrController::new(AbrConfig {
            min_bps: 1_500_000,
            max_bps: 100_000_000,
            initial_bps: 12_000_000,
            max_fps: 120,
            idle_refinement_delay_ms: 180,
        });

        // 1. Static desktop for 5 seconds (100 feedbacks with recv_bps ~ 0): bitrate must NOT
        //    climb to 100 Mbps and ambush the link on the next scroll!
        let idle_fb = FeedbackPacket {
            rtt_ms: 4,
            delay_gradient_ms: 0,
            loss_permille: 0,
            recv_bps: 100_000,
            ..Default::default()
        };
        for i in 1..=100u64 {
            abr.on_feedback(&idle_fb, i * 50);
        }
        assert_eq!(
            abr.current_bps(),
            12_000_000,
            "application-limited static desktop must not inflate target bitrate"
        );

        // 2. Non-congestive Wi-Fi random loss (4%, delay_gradient = 0ms): adaptive FEC ramps up,
        //    while bitrate holds steady instead of slashing 4K quality.
        let wifi_loss_fb = FeedbackPacket {
            rtt_ms: 18,
            delay_gradient_ms: 0,
            loss_permille: 40,
            recv_bps: 11_000_000,
            ..Default::default()
        };
        for i in 1..=10u64 {
            abr.on_feedback(&wifi_loss_fb, 6000 + i * 100);
        }
        assert!(abr.current_fec_ratio() >= 0.15, "random loss must raise FEC");
        assert_eq!(
            abr.current_bps(),
            12_000_000,
            "non-congestive random loss must hold bitrate while FEC protects frames"
        );

        // 3. True queue congestion (delay_gradient = 18ms): cuts bitrate promptly!
        let queue_fb = FeedbackPacket {
            rtt_ms: 45,
            delay_gradient_ms: 18,
            loss_permille: 20,
            recv_bps: 8_000_000,
            ..Default::default()
        };
        abr.on_feedback(&queue_fb, 8000);
        assert!(
            abr.current_bps() < 10_000_000,
            "real queueing congestion must cut bitrate promptly (got {})",
            abr.current_bps()
        );
    }

    #[test]
    fn frame_aware_scheduler_evicts_whole_stale_pframes_never_active_keyframe() {
        let mut sched = PriorityScheduler::new(64);
        // Queue IDR frame #1 (30 shards) and begin transmitting shard 0.
        for i in 0..30u8 {
            sched.push_p1_video(1, true, tagged_packet(1, i));
        }
        let first = sched.pop_next().unwrap();
        assert_eq!(first.0, Priority::P1Media);

        // Queue stale P-frame #2 (30 shards), then new P-frame #3 (20 shards) causing overflow.
        for i in 0..30u8 {
            sched.push_p1_video(2, false, tagged_packet(2, i));
        }
        for i in 0..20u8 {
            sched.push_p1_video(3, false, tagged_packet(3, i));
        }
        assert_eq!(sched.dropped_p1_frames, 1, "must evict whole stale P-frame #2");

        // All remaining 29 shards of active IDR frame #1 must come out completely intact!
        let mut idr_remaining = 0usize;
        let mut p2_seen = 0usize;
        let mut p3_seen = 0usize;
        while let Some((_, OutboundItem::Packet(d))) = sched.pop_next() {
            match d.payload[0] {
                1 => idr_remaining += 1,
                2 => p2_seen += 1,
                3 => p3_seen += 1,
                _ => unreachable!(),
            }
        }
        assert_eq!(idr_remaining, 29, "in-flight IDR frame must never be truncated");
        assert_eq!(p2_seen, 0, "evicted P-frame #2 must be dropped as a whole unit");
        assert_eq!(p3_seen, 20, "latest P-frame #3 must remain intact");
    }

    #[test]
    fn pmtud_upgrades_session_mtu_to_1440_and_4k_600kb_idr_recovers_under_10_percent_loss() {
        let (mut host, mut viewer) = make_paired_sessions();
        assert_eq!(host.video_mtu(), velodesk_protocol::DEFAULT_UDP_PACKET_LEN);

        // 1. PMTUD probe -> Pong upgrades host MTU to 1440B.
        host.probe_mtu(velodesk_protocol::LAN_UDP_PACKET_LEN as u16, 10)
            .unwrap();
        let probe_pkts = host.drain_outbound(4, 10).unwrap();
        assert_eq!(probe_pkts[0].1.len(), velodesk_protocol::LAN_UDP_PACKET_LEN);
        for (_, wire) in probe_pkts {
            let _ = viewer.on_datagram(&wire, 12).unwrap();
        }
        let pong_pkts = viewer.drain_outbound(4, 12).unwrap();
        let mut upgraded = false;
        for (_, wire) in pong_pkts {
            for ev in host.on_datagram(&wire, 14).unwrap() {
                if ev == SessionEvent::MtuUpdated(velodesk_protocol::LAN_UDP_PACKET_LEN) {
                    upgraded = true;
                }
            }
        }
        assert!(upgraded);
        assert_eq!(host.video_mtu(), velodesk_protocol::LAN_UDP_PACKET_LEN);

        // 2. Enable 20% Striped SIMD FEC and transmit a 600KB 4K IDR with 10% packet drop!
        host.abr_mut().on_feedback(
            &FeedbackPacket {
                rtt_ms: 4,
                delay_gradient_ms: 0,
                loss_permille: 50,
                recv_bps: 80_000_000,
                acked_ltr_id: 0,
                acked_frame_id: 0,
                ..Default::default()
            },
            20,
        );
        let idr_4k = VideoFramePayload {
            codec: VideoCodec::H265,
            chroma: ChromaFormat::Yuv420,
            width: 3840,
            height: 2160,
            ltr_mark_id: 1,
            ltr_ref_id: 0,
            host_latency_us: 0,
            dirty_rects: vec![],
            bitstream: Bytes::from((0..600_000).map(|i| ((i * 53) & 0xFF) as u8).collect::<Vec<_>>()),
        };
        host.send_video_frame(&idr_4k, PacketFlags::NONE.with(PacketFlags::KEYFRAME), 30)
            .unwrap();
        let pkts = host.drain_outbound(2048, 30).unwrap();
        let mut got_4k = false;
        for (idx, (_, mut wire_vec)) in pkts
            .into_iter()
            .map(|(p, b)| (p, b.to_vec()))
            .enumerate()
        {
            if idx % 10 == 3 {
                continue; // 10% loss across all 4K stripes!
            }
            for ev in viewer.on_datagram_in_place(&mut wire_vec, 34).unwrap() {
                if let SessionEvent::VideoFrame {
                    frame,
                    recovered_via_fec,
                    ..
                } = ev
                {
                    assert!(recovered_via_fec);
                    assert_eq!(frame.bitstream, idr_4k.bitstream);
                    got_4k = true;
                }
            }
        }
        assert!(got_4k, "600KB 4K IDR over 1440B MTU with 10% drop must recover with 0 NACK");
    }

    #[test]
    fn bpp_abr_scales_4k_to_120fps_at_high_bitrate_and_recommends_drs_when_starved() {
        let mut abr = AbrController::new(AbrConfig {
            min_bps: 1_500_000,
            max_bps: 120_000_000,
            initial_bps: 12_000_000,
            max_fps: 120,
            idle_refinement_delay_ms: 180,
        });
        abr.set_video_geometry(3840, 2160);

        // Ramp up on clean LAN link -> should reach 120fps at 4K!
        let clean = FeedbackPacket {
            rtt_ms: 2,
            delay_gradient_ms: 0,
            loss_permille: 0,
            recv_bps: 100_000_000,
            acked_ltr_id: 0,
            acked_frame_id: 0,
            ..Default::default()
        };
        for i in 1..=30u64 {
            abr.on_feedback(&clean, i * 50);
        }
        assert!(abr.current_bps() >= 80_000_000);
        assert_eq!(abr.current_fps(), 120);
        assert!((abr.recommended_drs_scale() - 1.0).abs() < 0.01);

        // Starve link severely -> ABR cuts bitrate and recommends DRS downscaling from 4K.
        let congested = FeedbackPacket {
            rtt_ms: 90,
            delay_gradient_ms: 35,
            loss_permille: 80,
            recv_bps: 4_000_000,
            acked_ltr_id: 0,
            acked_frame_id: 0,
            ..Default::default()
        };
        for i in 1..=25u64 {
            abr.on_feedback(&congested, 2000 + i * 350);
        }
        assert!(abr.recommended_drs_scale() < 0.9, "starved 4K must recommend DRS downscale");
    }

    #[tokio::test]
    async fn tuned_udp_socket_binds_cleanly() {
        let sock = bind_tuned_udp_socket("127.0.0.1:0".parse().unwrap(), DEFAULT_UDP_SOCKET_BUF_BYTES)
            .expect("tuned UDP socket bind must succeed");
        assert!(sock.local_addr().unwrap().port() > 0);
    }

    #[test]
    fn subframe_4_slice_4k_streaming_recovers_under_10_percent_loss() {
        use velodesk_protocol::VideoSlicePayload;

        let (mut host, mut viewer) = make_paired_sessions();
        host.abr_mut().on_feedback(
            &FeedbackPacket {
                rtt_ms: 4,
                delay_gradient_ms: 0,
                loss_permille: 50, // Enable 20% Striped SIMD FEC per slice
                recv_bps: 80_000_000,
                acked_ltr_id: 0,
                acked_frame_id: 0,
                ..Default::default()
            },
            10,
        );

        let pic_id = host.next_slice_picture_id();
        let mut expected = Vec::new();
        for s_idx in 0..4u8 {
            let mut band = vec![0u8, 0, 0, 1, 0x26, s_idx];
            band.extend(std::iter::repeat_n(0x40u8.wrapping_add(s_idx), 45_000));
            expected.extend_from_slice(&band);
            let slice = VideoSlicePayload {
                picture_id: pic_id,
                slice_idx: s_idx,
                slice_count: 4,
                frame: VideoFramePayload {
                    codec: VideoCodec::H265,
                    chroma: ChromaFormat::Yuv420P10,
                    width: 3840,
                    height: 2160,
                    ltr_mark_id: if s_idx == 0 { 1 } else { 0 },
                    ltr_ref_id: 0,
                    host_latency_us: 0,
                    dirty_rects: vec![],
                    bitstream: Bytes::from(band),
                },
            };
            host.send_video_slice(&slice, PacketFlags::NONE.with(PacketFlags::KEYFRAME), 100 + s_idx as u64)
                .unwrap();
        }
        assert_eq!(host.stats.video_slices_sent, 4);
        assert_eq!(host.stats.video_frames_sent, 1);

        let pkts = host.drain_outbound(2048, 105).unwrap();
        let mut got = None;
        for (idx, (_, wire)) in pkts.into_iter().enumerate() {
            if idx % 10 == 3 {
                continue; // 10% packet drop across all 4 slices!
            }
            for ev in viewer.on_datagram(&wire, 110).unwrap() {
                if let SessionEvent::VideoFrame {
                    frame,
                    recovered_via_fec,
                    flags,
                    ..
                } = ev
                {
                    assert!(flags.has(PacketFlags::SLICE_MODE));
                    assert!(recovered_via_fec);
                    assert_eq!(frame.chroma, ChromaFormat::Yuv420P10);
                    got = Some(frame.bitstream);
                }
            }
        }
        assert_eq!(viewer.stats.video_slices_received, 4);
        assert_eq!(got.unwrap().as_ref(), expected.as_slice());
    }
}
