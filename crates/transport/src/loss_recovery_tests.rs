//! Regression tests for decode-order delivery: a frame whose reference is missing must never reach
//! the decoder, lost frames must be recovered by NACK or keyframe resync, never skipped silently.

use bytes::Bytes;
use velodesk_protocol::{
    host_accept_handshake, ChromaFormat, DeviceIdentity, FeedbackPacket, MsgType, PacketFlags,
    PacketHeader, VideoCodec, VideoFramePayload, VideoSlicePayload, ViewerHandshake,
};

use crate::{AbrConfig, SessionEvent, VeloSession};

fn pair() -> (VeloSession, VeloSession) {
    let host_id = DeviceIdentity::generate();
    let (v_hs, init) = ViewerHandshake::start(0x5150);
    let (resp, host_c) = host_accept_handshake(0x5150, &host_id, &init).unwrap();
    let viewer_c = v_hs.finish(&resp, &host_id.public_key_bytes()).unwrap();
    (
        VeloSession::new(host_c, AbrConfig::default()),
        VeloSession::new(viewer_c, AbrConfig::default()),
    )
}

fn payload(size: usize, tag: u8) -> VideoFramePayload {
    VideoFramePayload {
        codec: VideoCodec::H265,
        chroma: ChromaFormat::Yuv420,
        width: 1920,
        height: 1080,
        ltr_mark_id: 0,
        ltr_ref_id: 0,
        host_latency_us: 0,
        dirty_rects: vec![],
        bitstream: Bytes::from((0..size).map(|i| (i as u8) ^ tag).collect::<Vec<_>>()),
    }
}

fn kf() -> PacketFlags {
    PacketFlags::NONE.with(PacketFlags::KEYFRAME)
}

/// Sends one frame and returns its sealed datagrams.
fn send(host: &mut VeloSession, size: usize, tag: u8, flags: PacketFlags, t: u64) -> Vec<Bytes> {
    host.send_video_frame(&payload(size, tag), flags, t)
        .unwrap();
    host.drain_outbound(4096, t)
        .unwrap()
        .into_iter()
        .map(|(_, b)| b)
        .collect()
}

fn header(wire: &Bytes) -> PacketHeader {
    PacketHeader::decode(wire).unwrap()
}

/// True for the `VideoData` shard `idx`.
fn is_data_shard(wire: &Bytes, idx: u16) -> bool {
    let h = header(wire);
    h.msg_type == MsgType::VideoData && h.frag_idx == idx
}

/// Delivers datagrams to `rx`, returning `(frame_id, bitstream)` of every video frame emitted.
fn deliver<'a>(
    rx: &mut VeloSession,
    wires: impl IntoIterator<Item = &'a Bytes>,
    t: u64,
) -> Vec<(u32, Bytes)> {
    let mut out = Vec::new();
    for w in wires {
        out.extend(video_frames(rx.on_datagram(w, t).unwrap()));
    }
    out
}

fn video_frames(events: Vec<SessionEvent>) -> Vec<(u32, Bytes)> {
    events
        .into_iter()
        .filter_map(|e| match e {
            SessionEvent::VideoFrame {
                frame_id, frame, ..
            } => Some((frame_id, frame.bitstream)),
            _ => None,
        })
        .collect()
}

fn ids(frames: &[(u32, Bytes)]) -> Vec<u32> {
    frames.iter().map(|(id, _)| *id).collect()
}

/// Moves everything `from` has queued to `to`; returns the events `to` produced.
fn pump(from: &mut VeloSession, to: &mut VeloSession, t: u64) -> Vec<SessionEvent> {
    let mut events = Vec::new();
    for (_, w) in from.drain_outbound(4096, t).unwrap() {
        events.extend(to.on_datagram(&w, t).unwrap());
    }
    events
}

fn keyframe_requests(events: &[SessionEvent]) -> usize {
    events
        .iter()
        .filter(|e| matches!(e, SessionEvent::KeyframeRequested(_)))
        .count()
}

#[test]
fn incomplete_older_frame_is_held_and_completed_by_nack_instead_of_skipped() {
    let (mut host, mut viewer) = pair();

    let f1 = send(&mut host, 20_000, 1, kf(), 0);
    assert_eq!(ids(&deliver(&mut viewer, &f1, 1)), vec![1]);

    // Frame 2 loses one data shard (FEC is off on a clean link); frame 3 arrives complete.
    let f2 = send(&mut host, 20_000, 2, PacketFlags::NONE, 8);
    let f3 = send(&mut host, 20_000, 3, PacketFlags::NONE, 16);
    let lost: Vec<Bytes> = f2.iter().filter(|w| is_data_shard(w, 3)).cloned().collect();
    assert_eq!(lost.len(), 1);
    assert!(deliver(&mut viewer, f2.iter().filter(|w| !is_data_shard(w, 3)), 10).is_empty());

    // Frame 3 references frame 2: it must be held back, not handed to the decoder.
    assert!(
        deliver(&mut viewer, &f3, 18).is_empty(),
        "frame 3 must wait for frame 2"
    );

    // NACK -> host retransmits the cached shard -> frames 2 and 3 come out together, in order.
    viewer.tick(20).unwrap();
    assert!(viewer.stats.nack_packets_sent >= 1);
    pump(&mut viewer, &mut host, 25);
    assert!(host.stats.nack_retransmits_sent >= 1);
    let mut released = Vec::new();
    for (_, w) in host.drain_outbound(64, 25).unwrap() {
        released.extend(video_frames(viewer.on_datagram(&w, 30).unwrap()));
    }
    assert_eq!(ids(&released), vec![2, 3]);
    assert_eq!(released[0].1, payload(20_000, 2).bitstream);
    assert_eq!(released[1].1, payload(20_000, 3).bitstream);
    assert_eq!(viewer.stats.keyframe_requests_sent, 0);
    assert_eq!(viewer.stats.video_frames_dropped_timeout, 0);

    // A late duplicate of the already-delivered shard must not deliver frame 2 again
    // (anti-replay rejects the identical datagram; if it got through, the frame is below the floor).
    let dup = viewer.on_datagram(&lost[0], 40);
    assert!(dup.map_or(true, |ev| video_frames(ev).is_empty()));
}

#[test]
fn unrecoverable_frame_drops_dependents_and_resyncs_on_next_keyframe() {
    let (mut host, mut viewer) = pair();
    assert_eq!(
        ids(&deliver(
            &mut viewer,
            &send(&mut host, 20_000, 1, kf(), 0),
            1
        )),
        vec![1]
    );

    let f2 = send(&mut host, 20_000, 2, PacketFlags::NONE, 8);
    deliver(&mut viewer, f2.iter().filter(|w| !is_data_shard(w, 0)), 9);
    assert!(deliver(
        &mut viewer,
        &send(&mut host, 20_000, 3, PacketFlags::NONE, 16),
        17
    )
    .is_empty());

    // NACKs go unanswered; once frame 2 misses the 100ms deadline the chain is broken.
    viewer.tick(20).unwrap();
    let _ = viewer.drain_outbound(64, 20).unwrap();
    viewer.tick(60).unwrap();
    assert_eq!(viewer.stats.keyframe_requests_sent, 0);
    viewer.tick(120).unwrap();
    assert_eq!(viewer.stats.video_frames_dropped_timeout, 1);
    assert_eq!(viewer.stats.keyframe_requests_sent, 1);
    assert_eq!(keyframe_requests(&pump(&mut viewer, &mut host, 121)), 1);

    // Further P-frames are undecodable and must not be delivered...
    assert!(deliver(
        &mut viewer,
        &send(&mut host, 20_000, 4, PacketFlags::NONE, 130),
        131
    )
    .is_empty());
    // ...until the keyframe restarts the chain.
    assert_eq!(
        ids(&deliver(
            &mut viewer,
            &send(&mut host, 20_000, 5, kf(), 140),
            141
        )),
        vec![5]
    );
    assert_eq!(
        ids(&deliver(
            &mut viewer,
            &send(&mut host, 20_000, 6, PacketFlags::NONE, 150),
            151
        )),
        vec![6]
    );
    assert_eq!(
        viewer.stats.video_frames_discarded, 2,
        "frames 3 and 4 were discarded"
    );
}

#[test]
fn keyframe_request_is_retried_until_a_keyframe_arrives() {
    let (mut host, mut viewer) = pair();
    deliver(&mut viewer, &send(&mut host, 20_000, 1, kf(), 0), 1);
    let f2 = send(&mut host, 20_000, 2, PacketFlags::NONE, 8);
    deliver(&mut viewer, f2.iter().filter(|w| !is_data_shard(w, 0)), 9);

    viewer.tick(120).unwrap();
    assert_eq!(viewer.stats.keyframe_requests_sent, 1);
    // The request is lost on the network.
    let _ = viewer.drain_outbound(64, 120).unwrap();

    viewer.tick(300).unwrap();
    assert_eq!(
        viewer.stats.keyframe_requests_sent, 1,
        "no retry before the retry interval"
    );
    viewer.tick(530).unwrap();
    assert_eq!(
        viewer.stats.keyframe_requests_sent, 2,
        "lost keyframe request must be retried"
    );
    assert_eq!(keyframe_requests(&pump(&mut viewer, &mut host, 530)), 1);

    deliver(&mut viewer, &send(&mut host, 20_000, 3, kf(), 540), 541);
    viewer.tick(2_000).unwrap();
    assert_eq!(
        viewer.stats.keyframe_requests_sent, 2,
        "no retries once back in sync"
    );
}

#[test]
fn keyframe_completing_behind_a_gap_is_delivered_immediately() {
    let (mut host, mut viewer) = pair();
    deliver(&mut viewer, &send(&mut host, 20_000, 1, kf(), 0), 1);

    let f2 = send(&mut host, 20_000, 2, PacketFlags::NONE, 8);
    let late: Vec<Bytes> = f2.iter().filter(|w| is_data_shard(w, 5)).cloned().collect();
    deliver(&mut viewer, f2.iter().filter(|w| !is_data_shard(w, 5)), 9);

    // A keyframe supersedes the incomplete frame 2: no need to wait for it.
    assert_eq!(
        ids(&deliver(
            &mut viewer,
            &send(&mut host, 20_000, 3, kf(), 16),
            17
        )),
        vec![3]
    );
    assert!(
        deliver(&mut viewer, &late, 30).is_empty(),
        "frame 2 is obsolete now"
    );
    assert_eq!(
        ids(&deliver(
            &mut viewer,
            &send(&mut host, 20_000, 4, PacketFlags::NONE, 33),
            34
        )),
        vec![4]
    );
    viewer.tick(200).unwrap();
    assert_eq!(viewer.stats.keyframe_requests_sent, 0);
    assert_eq!(viewer.stats.video_frames_dropped_timeout, 0);
}

#[test]
fn frame_lost_entirely_is_recovered_with_a_whole_frame_nack() {
    let (mut host, mut viewer) = pair();
    deliver(&mut viewer, &send(&mut host, 20_000, 1, kf(), 0), 1);

    // A tiny one-packet frame (typing) vanishes completely; the receiver never sees its ID.
    let f2 = send(&mut host, 600, 2, PacketFlags::NONE, 8);
    assert_eq!(f2.len(), 1);
    assert!(deliver(
        &mut viewer,
        &send(&mut host, 20_000, 3, PacketFlags::NONE, 16),
        17
    )
    .is_empty());

    viewer.tick(20).unwrap();
    pump(&mut viewer, &mut host, 22);
    assert_eq!(
        host.stats.nack_retransmits_sent, 1,
        "whole-frame NACK resends frame 2"
    );
    let mut released = Vec::new();
    for (_, w) in host.drain_outbound(64, 22).unwrap() {
        released.extend(video_frames(viewer.on_datagram(&w, 25).unwrap()));
    }
    assert_eq!(ids(&released), vec![2, 3]);
    assert_eq!(viewer.stats.keyframe_requests_sent, 0);
}

#[test]
fn fec_parity_never_overwrites_cached_data_shards_for_nack() {
    let (mut host, mut viewer) = pair();
    // 2% loss -> 10% FEC: 7 parity shards per 64-shard stripe, so stripe 0 / parity 0 is encoded as
    // frag_idx (7 - 1) << 5 = 192, the same number as data shard 192 (which lives in stripe 3).
    host.abr_mut().on_feedback(
        &FeedbackPacket {
            rtt_ms: 10,
            delay_gradient_ms: 0,
            loss_permille: 20,
            recv_bps: 50_000_000,
            acked_ltr_id: 0,
            acked_frame_id: 0,
            ..Default::default()
        },
        0,
    );
    let f1 = send(&mut host, 300_000, 1, kf(), 1);
    assert!(f1.iter().any(|w| {
        let h = header(w);
        h.msg_type == MsgType::VideoFec && h.frag_idx == 192
    }));

    // Lose data shards 192..=200 and every parity shard of stripe 3, so only a NACK can help.
    let dropped = |w: &Bytes| {
        let h = header(w);
        match h.msg_type {
            MsgType::VideoData => (192..=200).contains(&h.frag_idx),
            MsgType::VideoFec => (h.frag_idx >> 10) == 3,
            _ => false,
        }
    };
    assert!(deliver(&mut viewer, f1.iter().filter(|w| !dropped(w)), 5).is_empty());

    viewer.tick(20).unwrap();
    pump(&mut viewer, &mut host, 22);
    let resent: Vec<Bytes> = host
        .drain_outbound(64, 22)
        .unwrap()
        .into_iter()
        .map(|(_, b)| b)
        .collect();
    assert_eq!(resent.len(), 9);
    assert!(resent
        .iter()
        .all(|w| header(w).msg_type == MsgType::VideoData));
    let released = deliver(&mut viewer, &resent, 25);
    assert_eq!(ids(&released), vec![1]);
    assert_eq!(released[0].1, payload(300_000, 1).bitstream);
}

/// Sends a 4-slice picture; returns the datagrams of each slice separately.
fn send_picture(host: &mut VeloSession, flags: PacketFlags, tag: u8, t: u64) -> Vec<Vec<Bytes>> {
    let pic = host.next_slice_picture_id();
    (0..4u8)
        .map(|idx| {
            let slice = VideoSlicePayload {
                picture_id: pic,
                slice_idx: idx,
                slice_count: 4,
                frame: payload(6_000, tag.wrapping_add(idx)),
            };
            host.send_video_slice(&slice, flags, t).unwrap();
            host.drain_outbound(4096, t)
                .unwrap()
                .into_iter()
                .map(|(_, b)| b)
                .collect()
        })
        .collect()
}

fn picture_bitstream(tag: u8) -> Vec<u8> {
    (0..4u8)
        .flat_map(|idx| payload(6_000, tag.wrapping_add(idx)).bitstream.to_vec())
        .collect()
}

#[test]
fn slice_mode_late_first_slice_is_waited_for_not_skipped() {
    let (mut host, mut viewer) = pair();
    let p1 = send_picture(&mut host, kf(), 10, 0);
    let got = deliver(&mut viewer, p1.iter().flatten(), 1);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].1.as_ref(), picture_bitstream(10).as_slice());

    // Picture 2: slice 0 misses a shard while slices 1..3 complete first.
    let p2 = send_picture(&mut host, PacketFlags::NONE, 20, 16);
    assert!(deliver(
        &mut viewer,
        p2[0].iter().filter(|w| !is_data_shard(w, 1)),
        17
    )
    .is_empty());
    assert!(deliver(&mut viewer, p2[1..].iter().flatten(), 18).is_empty());

    viewer.tick(25).unwrap();
    pump(&mut viewer, &mut host, 27);
    let mut released = Vec::new();
    for (_, w) in host.drain_outbound(64, 27).unwrap() {
        released.extend(video_frames(viewer.on_datagram(&w, 30).unwrap()));
    }
    assert_eq!(released.len(), 1, "picture 2 must be rebuilt exactly once");
    assert_eq!(released[0].1.as_ref(), picture_bitstream(20).as_slice());
    assert_eq!(viewer.stats.keyframe_requests_sent, 0);
}

#[test]
fn slice_mode_unrecoverable_slice_requests_keyframe_and_skips_picture() {
    let (mut host, mut viewer) = pair();
    deliver(
        &mut viewer,
        send_picture(&mut host, kf(), 10, 0).iter().flatten(),
        1,
    );

    let p2 = send_picture(&mut host, PacketFlags::NONE, 20, 16);
    deliver(&mut viewer, p2[0].iter(), 17);
    deliver(
        &mut viewer,
        p2[1].iter().filter(|w| !is_data_shard(w, 0)),
        17,
    );
    assert!(deliver(&mut viewer, p2[2..].iter().flatten(), 18).is_empty());

    viewer.tick(25).unwrap();
    let _ = viewer.drain_outbound(64, 25).unwrap(); // NACK lost
    viewer.tick(130).unwrap();
    assert_eq!(viewer.stats.keyframe_requests_sent, 1);
    assert_eq!(keyframe_requests(&pump(&mut viewer, &mut host, 130)), 1);

    // A P-picture is still undecodable; the next keyframe picture restarts the stream.
    assert!(deliver(
        &mut viewer,
        send_picture(&mut host, PacketFlags::NONE, 30, 140)
            .iter()
            .flatten(),
        141
    )
    .is_empty());
    let p4 = deliver(
        &mut viewer,
        send_picture(&mut host, kf(), 40, 150).iter().flatten(),
        151,
    );
    assert_eq!(p4.len(), 1);
    assert_eq!(p4[0].1.as_ref(), picture_bitstream(40).as_slice());
}

#[test]
fn decoder_side_keyframe_request_drops_frames_until_keyframe() {
    let (mut host, mut viewer) = pair();
    deliver(&mut viewer, &send(&mut host, 20_000, 1, kf(), 0), 1);
    assert_eq!(
        ids(&deliver(
            &mut viewer,
            &send(&mut host, 20_000, 2, PacketFlags::NONE, 8),
            9
        )),
        vec![2]
    );

    // The local decoder failed on frame 2.
    viewer.request_keyframe(10).unwrap();
    assert_eq!(viewer.stats.keyframe_requests_sent, 1);
    assert_eq!(keyframe_requests(&pump(&mut viewer, &mut host, 10)), 1);

    assert!(deliver(
        &mut viewer,
        &send(&mut host, 20_000, 3, PacketFlags::NONE, 16),
        17
    )
    .is_empty());
    assert_eq!(
        ids(&deliver(
            &mut viewer,
            &send(&mut host, 20_000, 4, kf(), 24),
            25
        )),
        vec![4]
    );
}

fn ltr_frame(size: usize, tag: u8, ltr_mark_id: u16, ltr_ref_id: u16) -> VideoFramePayload {
    VideoFramePayload {
        ltr_mark_id,
        ltr_ref_id,
        ..payload(size, tag)
    }
}

fn send_ltr(
    host: &mut VeloSession,
    frame: VideoFramePayload,
    flags: PacketFlags,
    t: u64,
) -> Vec<Bytes> {
    host.send_video_frame(&frame, flags, t).unwrap();
    host.drain_outbound(4096, t)
        .unwrap()
        .into_iter()
        .map(|(_, b)| b)
        .collect()
}

fn ltr_recovery() -> PacketFlags {
    PacketFlags::NONE.with(PacketFlags::LTR_RECOVERY)
}

fn keyframe_request_ltr(events: &[SessionEvent]) -> Vec<u16> {
    events
        .iter()
        .filter_map(|e| match e {
            SessionEvent::KeyframeRequested(r) => Some(r.preferred_ltr_id),
            _ => None,
        })
        .collect()
}

#[test]
fn network_loss_resyncs_on_ltr_refresh_without_waiting_for_an_idr() {
    let (mut host, mut viewer) = pair();
    // IDR + two P-frames, every frame an LTR (as VideoToolbox does in low-latency mode).
    deliver(
        &mut viewer,
        &send_ltr(&mut host, ltr_frame(20_000, 1, 1, 0), kf(), 0),
        1,
    );
    deliver(
        &mut viewer,
        &send_ltr(&mut host, ltr_frame(20_000, 2, 2, 0), PacketFlags::NONE, 8),
        9,
    );
    deliver(
        &mut viewer,
        &send_ltr(&mut host, ltr_frame(20_000, 3, 3, 0), PacketFlags::NONE, 16),
        17,
    );

    // Frame 4 is lost beyond recovery.
    let f4 = send_ltr(&mut host, ltr_frame(20_000, 4, 4, 0), PacketFlags::NONE, 24);
    deliver(&mut viewer, f4.iter().filter(|w| !is_data_shard(w, 0)), 25);
    viewer.tick(30).unwrap();
    let _ = viewer.drain_outbound(64, 30).unwrap();
    viewer.tick(130).unwrap();

    // The request names the newest LTR the decoder holds.
    assert_eq!(
        keyframe_request_ltr(&pump(&mut viewer, &mut host, 131)),
        vec![3]
    );

    // A P-frame that is not an LTR refresh still cannot be decoded...
    assert!(deliver(
        &mut viewer,
        &send_ltr(&mut host, ltr_frame(5_000, 5, 5, 0), PacketFlags::NONE, 140),
        141
    )
    .is_empty());
    // ...but the LTR refresh predicted from LTR 3 resyncs the stream.
    let refresh = send_ltr(&mut host, ltr_frame(5_000, 6, 6, 3), ltr_recovery(), 150);
    assert_eq!(deliver(&mut viewer, &refresh, 151).len(), 1);
    assert_eq!(
        deliver(
            &mut viewer,
            &send_ltr(&mut host, ltr_frame(5_000, 7, 7, 0), PacketFlags::NONE, 160),
            161
        )
        .len(),
        1
    );
    viewer.tick(1_000).unwrap();
    assert_eq!(
        viewer.stats.keyframe_requests_sent, 1,
        "no retry once resynced"
    );
}

#[test]
fn decoder_failure_demands_an_idr_and_ignores_ltr_refresh() {
    let (mut host, mut viewer) = pair();
    deliver(
        &mut viewer,
        &send_ltr(&mut host, ltr_frame(20_000, 1, 1, 0), kf(), 0),
        1,
    );
    deliver(
        &mut viewer,
        &send_ltr(&mut host, ltr_frame(20_000, 2, 2, 0), PacketFlags::NONE, 8),
        9,
    );

    // The decoder failed: its reference buffers are unknown, so only an IDR is safe.
    viewer.request_keyframe(10).unwrap();
    assert_eq!(
        keyframe_request_ltr(&pump(&mut viewer, &mut host, 10)),
        vec![0]
    );

    let refresh = send_ltr(&mut host, ltr_frame(5_000, 3, 3, 2), ltr_recovery(), 16);
    assert!(
        deliver(&mut viewer, &refresh, 17).is_empty(),
        "LTR refresh is not enough after a decoder reset"
    );
    assert_eq!(
        deliver(
            &mut viewer,
            &send_ltr(&mut host, ltr_frame(20_000, 4, 4, 0), kf(), 24),
            25
        )
        .len(),
        1
    );

    // After the IDR, LTR recovery is possible again.
    let f5 = send_ltr(&mut host, ltr_frame(20_000, 5, 5, 0), PacketFlags::NONE, 32);
    deliver(&mut viewer, f5.iter().filter(|w| !is_data_shard(w, 1)), 33);
    viewer.tick(40).unwrap();
    let _ = viewer.drain_outbound(64, 40).unwrap();
    viewer.tick(140).unwrap();
    assert_eq!(
        keyframe_request_ltr(&pump(&mut viewer, &mut host, 141)),
        vec![4]
    );
}

#[test]
fn ltr_refresh_is_not_a_resync_point_before_any_ltr_was_confirmed() {
    let (mut host, mut viewer) = pair();
    // The receiver never decoded anything: it cannot start from an LTR refresh.
    let refresh = send_ltr(&mut host, ltr_frame(5_000, 1, 1, 9), ltr_recovery(), 0);
    assert!(deliver(&mut viewer, &refresh, 1).is_empty());
    assert_eq!(
        deliver(
            &mut viewer,
            &send_ltr(&mut host, ltr_frame(20_000, 2, 2, 0), kf(), 8),
            9
        )
        .len(),
        1
    );
}

#[test]
fn feedback_reports_the_confirmed_ltr_and_an_idr_resets_it() {
    let (mut host, mut viewer) = pair();
    deliver(
        &mut viewer,
        &send_ltr(&mut host, ltr_frame(5_000, 1, 11, 0), kf(), 0),
        1,
    );
    deliver(
        &mut viewer,
        &send_ltr(&mut host, ltr_frame(5_000, 2, 12, 0), PacketFlags::NONE, 8),
        9,
    );
    viewer.tick(60).unwrap();
    let acked: Vec<u16> = pump(&mut viewer, &mut host, 61)
        .into_iter()
        .filter_map(|e| match e {
            SessionEvent::FeedbackReceived(fb) => Some(fb.acked_ltr_id),
            _ => None,
        })
        .collect();
    assert_eq!(acked, vec![12]);

    // An IDR without an LTR mark flushes the references.
    deliver(
        &mut viewer,
        &send_ltr(&mut host, ltr_frame(5_000, 3, 0, 0), kf(), 70),
        71,
    );
    viewer.tick(120).unwrap();
    let acked: Vec<u16> = pump(&mut viewer, &mut host, 121)
        .into_iter()
        .filter_map(|e| match e {
            SessionEvent::FeedbackReceived(fb) => Some(fb.acked_ltr_id),
            _ => None,
        })
        .collect();
    assert_eq!(acked, vec![0]);
}

#[test]
fn keyframe_behind_missing_frame_and_completed_p_frame_jumps_immediately() {
    let (mut host, mut viewer) = pair();
    assert_eq!(
        ids(&deliver(&mut viewer, &send(&mut host, 20_000, 1, kf(), 0), 1)),
        vec![1]
    );

    // Frame 2 is missing a shard; frame 3 (P-frame) completes and sits in `ready` ahead of frame 4 (IDR).
    let f2 = send(&mut host, 20_000, 2, PacketFlags::NONE, 8);
    deliver(&mut viewer, f2.iter().filter(|w| !is_data_shard(w, 2)), 9);
    assert!(deliver(&mut viewer, &send(&mut host, 20_000, 3, PacketFlags::NONE, 16), 17).is_empty());

    // Frame 4 (IDR) supersedes both missing frame 2 and dependent frame 3 immediately.
    assert_eq!(
        ids(&deliver(&mut viewer, &send(&mut host, 20_000, 4, kf(), 24), 25)),
        vec![4]
    );
    assert_eq!(viewer.stats.keyframe_requests_sent, 0);
    assert!(viewer.stats.video_frames_discarded >= 1);
}

#[test]
fn decoder_failure_right_after_ltr_loss_immediately_upgrades_to_idr_request() {
    let (mut host, mut viewer) = pair();
    deliver(
        &mut viewer,
        &send_ltr(&mut host, ltr_frame(20_000, 1, 1, 0), kf(), 0),
        1,
    );
    deliver(
        &mut viewer,
        &send_ltr(&mut host, ltr_frame(20_000, 2, 2, 0), PacketFlags::NONE, 8),
        9,
    );
    // Frame 3 lost -> network loss emits LTR refresh request at t=130.
    let f3 = send_ltr(&mut host, ltr_frame(20_000, 3, 3, 0), PacketFlags::NONE, 16);
    deliver(&mut viewer, f3.iter().filter(|w| !is_data_shard(w, 0)), 17);
    viewer.tick(130).unwrap();
    assert_eq!(
        keyframe_request_ltr(&pump(&mut viewer, &mut host, 130)),
        vec![2]
    );

    // 20ms later (< 100ms throttle) the decoder fails: must immediately send an IDR request (0).
    viewer.request_keyframe(150).unwrap();
    assert_eq!(
        keyframe_request_ltr(&pump(&mut viewer, &mut host, 150)),
        vec![0]
    );
}
