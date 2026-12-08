//! Loss measured from transport sequence numbers, and RTT from feedback timestamp echoes.

use bytes::Bytes;
use velodesk_protocol::{
    host_accept_handshake, ChromaFormat, DeviceIdentity, FeedbackPacket, PacketFlags, VideoCodec,
    VideoFramePayload, ViewerHandshake,
};

use crate::{AbrConfig, SessionEvent, VeloSession};

fn pair() -> (VeloSession, VeloSession) {
    let host_id = DeviceIdentity::generate();
    let (v_hs, init) = ViewerHandshake::start(0x7777);
    let (resp, host_c) = host_accept_handshake(0x7777, &host_id, &init).unwrap();
    let viewer_c = v_hs.finish(&resp, &host_id.public_key_bytes()).unwrap();
    (
        VeloSession::new(host_c, AbrConfig::default()),
        VeloSession::new(viewer_c, AbrConfig::default()),
    )
}

fn frame(size: usize) -> VideoFramePayload {
    VideoFramePayload {
        codec: VideoCodec::H265,
        chroma: ChromaFormat::Yuv420,
        width: 1920,
        height: 1080,
        ltr_mark_id: 0,
        ltr_ref_id: 0,
        host_latency_us: 0,
        dirty_rects: vec![],
        bitstream: Bytes::from(vec![0x42u8; size]),
    }
}

fn feedbacks(events: Vec<SessionEvent>) -> Vec<FeedbackPacket> {
    events
        .into_iter()
        .filter_map(|e| match e {
            SessionEvent::FeedbackReceived(fb) => Some(fb),
            _ => None,
        })
        .collect()
}

#[test]
fn loss_repaired_by_fec_is_still_reported_so_fec_does_not_switch_itself_off() {
    let (mut host, mut viewer) = pair();
    // Start with FEC on (as if loss had been reported earlier).
    host.abr_mut().on_feedback(
        &FeedbackPacket {
            rtt_ms: 10,
            loss_permille: 50,
            recv_bps: 50_000_000,
            ..Default::default()
        },
        0,
    );
    assert!(host.abr().current_fec_ratio() > 0.0);

    let mut t = 0u64;
    let mut reported = Vec::new();
    for i in 0..20u64 {
        t += 16;
        let flags = if i == 0 {
            PacketFlags::NONE.with(PacketFlags::KEYFRAME)
        } else {
            PacketFlags::NONE
        };
        host.send_video_frame(&frame(30_000), flags, t).unwrap();
        for (idx, (_, w)) in host
            .drain_outbound(4096, t)
            .unwrap()
            .into_iter()
            .enumerate()
        {
            if idx % 20 == 7 {
                continue; // 5% loss, always repaired by FEC
            }
            viewer.on_datagram(&w, t + 1).unwrap();
        }
        viewer.tick(t + 2).unwrap();
        for (_, w) in viewer.drain_outbound(64, t + 2).unwrap() {
            reported.extend(feedbacks(host.on_datagram(&w, t + 3).unwrap()));
        }
    }
    assert_eq!(viewer.stats.video_frames_received, 20);
    assert_eq!(viewer.stats.nack_packets_sent, 0, "FEC repaired everything");
    let last = reported.last().expect("feedback was sent");
    assert!(
        (30..=70).contains(&last.loss_permille),
        "5% packet loss must be reported even though FEC hid it, got {}‰",
        last.loss_permille
    );
    assert!(
        host.abr().current_fec_ratio() > 0.0,
        "FEC must stay on while the link drops packets"
    );
}

#[test]
fn clean_link_reports_zero_loss() {
    let (mut host, mut viewer) = pair();
    let mut last = None;
    for i in 0..10u64 {
        let t = i * 16;
        host.send_video_frame(
            &frame(10_000),
            PacketFlags::NONE.with(PacketFlags::KEYFRAME),
            t,
        )
        .unwrap();
        for (_, w) in host.drain_outbound(4096, t).unwrap() {
            viewer.on_datagram(&w, t + 1).unwrap();
        }
        viewer.tick(t + 60).unwrap();
        for (_, w) in viewer.drain_outbound(64, t + 60).unwrap() {
            last = feedbacks(host.on_datagram(&w, t + 61).unwrap())
                .pop()
                .or(last);
        }
    }
    assert_eq!(last.unwrap().loss_permille, 0);
}

/// Feedback flows both ways every 50ms; each side derives RTT from the other's timestamp echo.
#[test]
fn rtt_is_measured_from_feedback_echoes_within_a_few_intervals() {
    let (mut host, mut viewer) = pair();
    let one_way = 35u64; // 70ms RTT
    let mut in_flight_to_host: Vec<(u64, Bytes)> = Vec::new();
    let mut in_flight_to_viewer: Vec<(u64, Bytes)> = Vec::new();
    let mut rtt_events = Vec::new();

    for t in (0..=400u64).step_by(5) {
        host.tick(t).unwrap();
        viewer.tick(t).unwrap();
        for (_, w) in host.drain_outbound(64, t).unwrap() {
            in_flight_to_viewer.push((t + one_way, w));
        }
        for (_, w) in viewer.drain_outbound(64, t).unwrap() {
            in_flight_to_host.push((t + one_way, w));
        }
        for (_, w) in in_flight_to_viewer.iter().filter(|(at, _)| *at <= t) {
            viewer.on_datagram(w, t).unwrap();
        }
        in_flight_to_viewer.retain(|(at, _)| *at > t);
        for (_, w) in in_flight_to_host.iter().filter(|(at, _)| *at <= t) {
            for e in host.on_datagram(w, t).unwrap() {
                if let SessionEvent::RttUpdated(r) = e {
                    rtt_events.push((t, r));
                }
            }
        }
        in_flight_to_host.retain(|(at, _)| *at > t);
    }

    let (first_t, _) = rtt_events.first().copied().expect("RTT must be measured");
    assert!(
        first_t <= 200,
        "first RTT sample after {first_t}ms (keepalive-only RTT took 15s)"
    );
    let rtt = host.current_rtt_ms();
    assert!((60..=80).contains(&rtt), "host RTT {rtt}ms, expected ~70ms");
    let rtt_v = viewer.current_rtt_ms();
    assert!(
        (60..=80).contains(&rtt_v),
        "viewer RTT {rtt_v}ms, expected ~70ms"
    );
}

#[test]
fn paced_drain_spreads_a_large_frame_but_never_holds_input() {
    use crate::{Pacer, Priority};
    use velodesk_protocol::InputEvent;

    let (mut host, _viewer) = pair();
    let mut pacer = Pacer::new(Pacer::MIN_RATE_BPS);
    let frame_interval = std::time::Duration::from_micros(16_667);
    // ~300 KB keyframe at the default 10 Mbps target.
    host.send_video_frame(
        &frame(300_000),
        PacketFlags::NONE.with(PacketFlags::KEYFRAME),
        0,
    )
    .unwrap();

    let first = host
        .drain_outbound_paced(&mut pacer, frame_interval, 0, 0)
        .unwrap();
    assert!(
        !first.is_empty() && first.len() < 40,
        "only a short burst leaves at once: {}",
        first.len()
    );
    assert!(host.has_queued_media());

    // Input queued behind the frame still leaves immediately.
    host.enqueue_input(InputEvent::MouseMoveRel { dx: 1, dy: 1 });
    let now = host
        .drain_outbound_paced(&mut pacer, frame_interval, 0, 100)
        .unwrap();
    assert_eq!(now.first().map(|(p, _)| *p), Some(Priority::P0Control));

    // The rest drains within about one frame interval at 1ms ticks.
    let mut sent = first.len() + now.len();
    let mut done_at = None;
    for ms in 1..=40u64 {
        sent += host
            .drain_outbound_paced(&mut pacer, frame_interval, ms, ms * 1000)
            .unwrap()
            .len();
        if !host.has_queued_media() {
            done_at = Some(ms);
            break;
        }
    }
    let done_at = done_at.expect("frame must finish draining");
    assert!(
        (8..=20).contains(&done_at),
        "frame drained after {done_at}ms"
    );
    assert!(sent > 250);
}

#[test]
fn frame_timing_reports_host_latency_and_receive_time_including_nack_wait() {
    let (mut host, mut viewer) = pair();
    let mut vf = frame(20_000);
    vf.host_latency_us = 7_500;
    host.send_video_frame(&vf, PacketFlags::NONE.with(PacketFlags::KEYFRAME), 0)
        .unwrap();
    let wires = host.drain_outbound(4096, 0).unwrap();
    // One shard is lost; the rest arrive at t=10, the retransmit completes the frame at t=42.
    for (i, (_, w)) in wires.iter().enumerate() {
        if i != 2 {
            viewer.on_datagram(w, 10).unwrap();
        }
    }
    viewer.tick(25).unwrap();
    for (_, w) in viewer.drain_outbound(64, 25).unwrap() {
        host.on_datagram(&w, 30).unwrap();
    }
    let mut got = None;
    for (_, w) in host.drain_outbound(64, 30).unwrap() {
        for e in viewer.on_datagram(&w, 42).unwrap() {
            if let SessionEvent::VideoFrame {
                frame, receive_ms, ..
            } = e
            {
                got = Some((frame.host_latency_us, receive_ms));
            }
        }
    }
    assert_eq!(
        got,
        Some((7_500, 32)),
        "host latency carried; receive time includes the NACK round trip"
    );
}
