pub mod crypto;
pub mod error;
pub mod fec;
pub mod header;
pub mod messages;

pub use crypto::{
    host_accept_handshake, AuthChallenge, AuthProof, DeviceIdentity, HandshakeInit, HandshakeResp,
    PasswordVerifier, Role, SessionCrypto, ViewerHandshake,
};
pub use error::{ProtocolError, Result};
pub use fec::{
    fragment_frame, AdaptiveFecPolicy, FrameReassembler, ReassembledFrame, MAX_DATA_SHARDS,
    MAX_SHARD_LEN,
};
pub use header::{
    MsgType, PacketFlags, PacketHeader, WirePacket, AEAD_TAG_LEN, HEADER_LEN,
    MAX_PLAINTEXT_PAYLOAD_LEN, MAX_UDP_PACKET_LEN, PROTOCOL_VERSION,
};
pub use messages::{
    CandidateKind, ChromaFormat, ClipboardAckPacket, ClipboardKind, ClipboardPayload, CursorImage,
    CursorUpdate, DeviceId, DirtyRect, FeedbackPacket, IceCandidate, InputEvent, KeepalivePacket,
    KeyframeReq, NackPacket, PunchPacket, RelayBindPacket, RelayToken, SignalingMessage,
    SpecialAction, VideoCodec, VideoFramePayload, MAX_CLIPBOARD_UNCOMPRESSED_LEN,
};

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;

    #[test]
    fn header_roundtrip_is_exact_16_bytes() {
        let h = PacketHeader::new(
            MsgType::VideoData,
            PacketFlags::NONE
                .with(PacketFlags::ENCRYPTED)
                .with(PacketFlags::KEYFRAME)
                .with(PacketFlags::LTR_MARK),
            0x1234_5678,
            42,
            3,
            10,
            999,
        );
        let raw = h.to_bytes();
        assert_eq!(raw.len(), 16);
        let decoded = PacketHeader::decode(&raw).unwrap();
        assert_eq!(h, decoded);
        assert!(decoded.flags.is_encrypted());
        assert!(decoded.flags.is_keyframe());
        assert!(decoded.flags.is_ltr_mark());
        assert!(!decoded.flags.is_refinement());
    }

    #[test]
    fn device_id_formatting_and_validation() {
        let id = DeviceId::new(382_910_465).unwrap();
        assert_eq!(id.to_string(), "382 910 465");
        assert_eq!(DeviceId::parse_str("382 910 465").unwrap(), id);
        assert_eq!(DeviceId::parse_str("382-910-465").unwrap(), id);
        assert!(DeviceId::new(99_999_999).is_err());
        let rnd = DeviceId::random();
        assert!((DeviceId::MIN..=DeviceId::MAX).contains(&rnd.as_u32()));
    }

    #[test]
    fn handshake_e2ee_auth_and_anti_replay() {
        let host_id = DeviceIdentity::generate();
        let host_pub = host_id.public_key_bytes();
        let session_id = 0xCAFE_BABE;

        let (viewer_hs, init) = ViewerHandshake::start(session_id);
        let (resp, mut host_crypto) = host_accept_handshake(session_id, &host_id, &init).unwrap();
        let viewer_crypto = viewer_hs.finish(&resp, &host_pub).unwrap();

        // Zero-plaintext password check bound to session auth key.
        let stored = PasswordVerifier::from_password("MySuperSecret#2026");
        let challenge = AuthChallenge {
            password_salt: stored.salt,
            challenge_nonce: [7u8; 32],
        };
        let proof = PasswordVerifier::compute_proof(
            viewer_crypto.auth_key(),
            "MySuperSecret#2026",
            &challenge.password_salt,
            &challenge.challenge_nonce,
        );
        assert!(stored.verify_proof(host_crypto.auth_key(), &challenge.challenge_nonce, &proof));

        let bad_proof = PasswordVerifier::compute_proof(
            viewer_crypto.auth_key(),
            "WrongPassword",
            &challenge.password_salt,
            &challenge.challenge_nonce,
        );
        assert!(!stored.verify_proof(
            host_crypto.auth_key(),
            &challenge.challenge_nonce,
            &bad_proof
        ));

        // Seal & open input packet + verify tamper rejection + replay rejection.
        let pkt = WirePacket::new(
            PacketHeader::new(
                MsgType::InputEvent,
                PacketFlags::NONE,
                session_id,
                1,
                0,
                1,
                10,
            ),
            InputEvent::MouseMoveRel { dx: 12, dy: -4 }.encode(),
        );
        let wire = viewer_crypto.seal(&pkt).unwrap();
        assert!(wire.len() <= MAX_UDP_PACKET_LEN);

        // Tamper with header AAD -> must fail!
        let mut tampered = wire.to_vec();
        tampered[15] ^= 0x01;
        assert!(host_crypto.open(&tampered).is_err());

        // Legitimate decrypt succeeds.
        let opened = host_crypto.open(&wire).unwrap();
        assert_eq!(
            InputEvent::decode(&opened.payload).unwrap(),
            InputEvent::MouseMoveRel { dx: 12, dy: -4 }
        );

        // Replaying the exact same wire datagram must be rejected!
        assert!(matches!(
            host_crypto.open(&wire),
            Err(ProtocolError::ReplayDetected { .. })
        ));
    }

    #[test]
    fn reed_solomon_fec_recovers_frame_with_zero_retransmission() {
        let frame_data: Vec<u8> = (0..25_000).map(|i| (i % 251) as u8).collect();
        let packets = fragment_frame(
            1,
            100,
            PacketFlags::NONE.with(PacketFlags::KEYFRAME),
            50,
            &frame_data,
            0.20, // 20% parity shards
        )
        .unwrap();

        let data_shards = packets[0].header.frag_cnt as usize;
        let parity_shards = packets.len() - data_shards;
        assert!(parity_shards >= 4);

        // Drop the first `parity_shards` data packets completely!
        let mut reassembler = FrameReassembler::new(80);
        let mut recovered = None;
        for pkt in packets.iter().skip(parity_shards) {
            if let Some(frame) = reassembler.push(pkt, 1000).unwrap() {
                recovered = Some(frame);
                break;
            }
        }
        let frame = recovered.expect("FEC should reconstruct frame immediately");
        assert!(frame.recovered_via_fec);
        assert_eq!(frame.data.as_ref(), frame_data.as_slice());
    }

    #[test]
    fn reed_solomon_fec_recovers_even_when_tail_parity_shards_are_dropped() {
        let frame_data: Vec<u8> = (0..18_000).map(|i| ((i * 17) % 251) as u8).collect();
        let packets = fragment_frame(
            1,
            200,
            PacketFlags::NONE,
            100,
            &frame_data,
            0.30, // plenty of parity shards
        )
        .unwrap();

        let data_shards = packets[0].header.frag_cnt as usize;
        let parity_shards = packets.len() - data_shards;
        assert!(parity_shards >= 4);

        // Drop 2 data shards AND drop the last 2 parity shards (receiver sees smaller max_parity_idx!).
        let mut reassembler = FrameReassembler::new(80);
        let mut recovered = None;
        for (i, pkt) in packets.iter().enumerate() {
            if i == 1 || i == 4 || i >= packets.len() - 2 {
                continue;
            }
            if let Some(frame) = reassembler.push(pkt, 2000).unwrap() {
                recovered = Some(frame);
                break;
            }
        }
        let frame = recovered.expect("FEC must reconstruct even with tail parity shards dropped");
        assert!(frame.recovered_via_fec);
        assert_eq!(frame.data.as_ref(), frame_data.as_slice());
    }

    #[test]
    fn late_nack_shard_arriving_several_frames_later_passes_anti_replay() {
        let host_id = DeviceIdentity::generate();
        let host_pub = host_id.public_key_bytes();
        let session_id = 0xABCD;
        let (v_hs, init) = ViewerHandshake::start(session_id);
        let (resp, host_crypto) = host_accept_handshake(session_id, &host_id, &init).unwrap();
        let mut viewer_crypto = v_hs.finish(&resp, &host_pub).unwrap();

        let late_pkt = WirePacket::new(
            PacketHeader::new(MsgType::VideoData, PacketFlags::NONE, session_id, 1, 2, 10, 10),
            Bytes::from_static(b"shard-2"),
        );
        let late_wire = host_crypto.seal(&late_pkt).unwrap();

        // Advance receiver by 10 full frames first (frame_id = 11).
        let newer_pkt = WirePacket::new(
            PacketHeader::new(MsgType::VideoData, PacketFlags::NONE, session_id, 11, 9, 10, 170),
            Bytes::from_static(b"shard-9"),
        );
        let newer_wire = host_crypto.seal(&newer_pkt).unwrap();
        assert!(viewer_crypto.open(&newer_wire).is_ok());

        // Late NACKed shard from frame 1 (10 frames = ~166ms behind) must STILL be accepted!
        assert!(viewer_crypto.open(&late_wire).is_ok());
        // But replaying it a second time must be rejected!
        assert!(matches!(
            viewer_crypto.open(&late_wire),
            Err(ProtocolError::ReplayDetected { .. })
        ));
    }

    #[test]
    fn cursor_and_clipboard_zstd_compression_roundtrip() {
        // 32x32 solid RGBA cursor compresses dramatically with Zstd.
        let rgba = vec![0xAAu8; 32 * 32 * 4];
        let cur = CursorUpdate::from_rgba(32, 32, 4, 4, &rgba).unwrap();
        let encoded = cur.encode();
        assert!(encoded.len() < 200);
        let decoded = CursorUpdate::decode(encoded).unwrap();
        assert_eq!(decoded.hash, cur.hash);
        assert_eq!(decoded.decompress_rgba().unwrap().unwrap(), rgba);

        let text = "fn velodesk_fast() { println!(\"zero-latency\"); }\n".repeat(40);
        let clip = ClipboardPayload::compress(ClipboardKind::Utf8Text, text.as_bytes()).unwrap();
        assert!(clip.zstd_data.len() < text.len() / 5);
        let clip_dec = ClipboardPayload::decode(clip.encode()).unwrap();
        assert_eq!(clip_dec.decompress().unwrap(), text.as_bytes());
    }

    #[test]
    fn video_frame_payload_with_dirty_rects_and_ltr() {
        let vf = VideoFramePayload {
            codec: VideoCodec::H265,
            chroma: ChromaFormat::Yuv444,
            width: 2560,
            height: 1440,
            ltr_mark_id: 12,
            ltr_ref_id: 9,
            dirty_rects: vec![DirtyRect {
                x: 100,
                y: 200,
                width: 640,
                height: 360,
            }],
            bitstream: Bytes::from_static(b"\x00\x00\x00\x01\x40\x01"),
        };
        let enc = vf.encode().unwrap();
        let dec = VideoFramePayload::decode(enc).unwrap();
        assert_eq!(vf, dec);
    }
}
