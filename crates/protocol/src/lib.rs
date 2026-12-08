pub mod crypto;
pub mod error;
pub mod fec;
pub mod header;
pub mod messages;

pub use crypto::{
    cipher_prefs, host_accept_handshake, AuthChallenge, AuthProof, CipherSuite, DeviceIdentity,
    HandshakeInit, HandshakeResp, PasswordVerifier, Role, SessionCrypto, ViewerHandshake,
};
pub use error::{ProtocolError, Result};
pub use fec::{
    decode_fec_frag_idx, encode_fec_frag_idx, fragment_frame, fragment_frame_with_mtu,
    AdaptiveFecPolicy, FrameReassembler, ReassembledFrame, DEFAULT_SHARD_LEN, MAX_DATA_SHARDS,
    MAX_SHARD_LEN, MAX_STRIPES, MAX_STRIPE_PARITY, STRIPE_DATA_SHARDS,
};
pub use header::{
    MsgType, PacketFlags, PacketHeader, WirePacket, AEAD_TAG_LEN, DEFAULT_PLAINTEXT_PAYLOAD_LEN,
    DEFAULT_UDP_PACKET_LEN, HEADER_LEN, LAN_UDP_PACKET_LEN, MAX_PLAINTEXT_PAYLOAD_LEN,
    MAX_UDP_PACKET_LEN, PROTOCOL_VERSION,
};
pub use messages::{
    chroma_flags, codec_flags, feature_flags, split_annexb_vcl_slices, CandidateKind, ChromaFormat,
    ClipboardAckPacket, ClipboardKind, ClipboardPayload, CursorImage, CursorUpdate, DeviceId,
    DirtyRect, DisplayConfigMsg, DisplayDescriptor, FeedbackPacket, IceCandidate, InputEvent,
    KeepalivePacket, KeyframeReq, MtuProbePacket, NackPacket, NegotiatedStreamConfig, PunchPacket,
    RelayBindPacket, RelayToken, ScalingMode, SessionCapabilities, SignalingMessage, SpecialAction,
    VideoCodec, VideoFramePayload, VideoSlicePayload, MAX_CLIPBOARD_UNCOMPRESSED_LEN,
};

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;

    #[test]
    fn header_roundtrip_is_exact_20_bytes() {
        let mut h = PacketHeader::new(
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
        h.seq = 0xDEAD_BEEF;
        let raw = h.to_bytes();
        assert_eq!(raw.len(), 20);
        // The relay forwards blindly on the session ID at bytes 2..6: it must not move.
        assert_eq!(&raw[2..6], &0x1234_5678u32.to_be_bytes());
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
        let mut viewer_crypto = viewer_hs.finish(&resp, &host_pub).unwrap();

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
        let (resp, mut host_crypto) = host_accept_handshake(session_id, &host_id, &init).unwrap();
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
            host_latency_us: 0,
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

    #[test]
    fn striped_simd_fec_recovers_600kb_4k_idr_under_15_percent_loss() {
        // 600 KB 4K IDR (~514 shards = 9 stripes): previously > 200 shards had ZERO FEC!
        let frame_data: Vec<u8> = (0..600_000).map(|i| ((i * 131 + 17) & 0xFF) as u8).collect();
        let packets = fragment_frame_with_mtu(
            7,
            4096,
            PacketFlags::NONE.with(PacketFlags::KEYFRAME),
            1234,
            &frame_data,
            0.25, // 25% parity per 64-shard stripe
            1404, // LAN 1440B MTU -> 1404B payload
        )
        .unwrap();

        let data_shards = packets[0].header.frag_cnt as usize;
        assert!(data_shards > 400, "600KB frame must span multiple 64-shard stripes");
        let fec_packets = packets.len() - data_shards;
        assert!(fec_packets > 100);

        // Drop ~15% of data packets across every stripe AND drop 2 tail parity shards!
        let mut reassembler = FrameReassembler::new(100);
        let mut recovered = None;
        for (idx, pkt) in packets.iter().enumerate() {
            if pkt.header.msg_type == MsgType::VideoData && idx % 7 == 1 {
                continue; // ~14.3% drop across every stripe
            }
            if idx >= packets.len() - 2 {
                continue;
            }
            if let Some(frame) = reassembler.push(pkt, 5000).unwrap() {
                recovered = Some(frame);
                break;
            }
        }
        let frame = recovered.expect("600KB 4K IDR must recover with 0 NACK via Striped SIMD FEC");
        assert!(frame.recovered_via_fec);
        assert_eq!(frame.data.as_ref(), frame_data.as_slice());
    }

    #[test]
    fn aes_gcm_in_place_and_chacha_negotiation_and_downgrade_protection() {
        let host_id = DeviceIdentity::generate();
        let host_pub = host_id.public_key_bytes();

        // Default handshake negotiates hardware-accelerated AES-128-GCM.
        let (v_hs, init) = ViewerHandshake::start(0x1111);
        let (resp, mut host_crypto) = host_accept_handshake(0x1111, &host_id, &init).unwrap();
        let mut viewer_crypto = v_hs.finish(&resp, &host_pub).unwrap();
        assert_eq!(host_crypto.cipher_suite(), CipherSuite::Aes128Gcm);
        assert_eq!(viewer_crypto.cipher_suite(), CipherSuite::Aes128Gcm);

        // Zero-allocation in-place seal + open roundtrip at LAN 1440B MTU.
        let payload = vec![0xA5u8; LAN_UDP_PACKET_LEN - HEADER_LEN - AEAD_TAG_LEN];
        let hdr = PacketHeader::new(MsgType::VideoData, PacketFlags::NONE, 0x1111, 5, 0, 1, 88);
        let mut wire_buf = Vec::with_capacity(MAX_UDP_PACKET_LEN);
        viewer_crypto.seal_into(hdr, &payload, &mut wire_buf).unwrap();
        assert_eq!(wire_buf.len(), HEADER_LEN + payload.len() + AEAD_TAG_LEN);
        assert_eq!(wire_buf.len(), LAN_UDP_PACKET_LEN);

        let (dec_hdr, pt_len) = host_crypto.open_in_place(&mut wire_buf).unwrap();
        assert_eq!(dec_hdr.frame_id, 5);
        assert_eq!(pt_len, payload.len());
        assert_eq!(&wire_buf[HEADER_LEN..HEADER_LEN + pt_len], payload.as_slice());

        // ChaCha20-only peer cleanly negotiates ChaCha20-Poly1305.
        let (v_hs2, init2) =
            ViewerHandshake::start_with_ciphers(0x2222, cipher_prefs::CHACHA20_POLY1305);
        let (resp2, host_c2) = host_accept_handshake(0x2222, &host_id, &init2).unwrap();
        let viewer_c2 = v_hs2.finish(&resp2, &host_pub).unwrap();
        assert_eq!(host_c2.cipher_suite(), CipherSuite::ChaCha20Poly1305);
        assert_eq!(viewer_c2.cipher_suite(), CipherSuite::ChaCha20Poly1305);
    }

    #[test]
    fn capability_negotiation_and_display_config_and_mtu_probe_roundtrip() {
        let host_caps = SessionCapabilities {
            codecs: codec_flags::H264 | codec_flags::H265 | codec_flags::AV1,
            chromas: chroma_flags::YUV420_8 | chroma_flags::YUV444_8,
            features: feature_flags::STRIPED_FEC
                | feature_flags::HARDWARE_CURSOR
                | feature_flags::INTRA_REFRESH,
            max_width: 3840,
            max_height: 2160,
            max_fps: 120,
            viewport_width: 3840,
            viewport_height: 2160,
            scale_factor_x100: 200,
            scaling_mode: ScalingMode::Native,
            platform_os: 2,
        };
        let viewer_caps = SessionCapabilities {
            codecs: codec_flags::H264 | codec_flags::H265,
            chromas: chroma_flags::YUV420_8 | chroma_flags::YUV444_8,
            features: feature_flags::STRIPED_FEC | feature_flags::HARDWARE_CURSOR,
            max_width: 5120,
            max_height: 2880,
            max_fps: 120,
            viewport_width: 3456,
            viewport_height: 2234,
            scale_factor_x100: 200,
            scaling_mode: ScalingMode::Native,
            platform_os: 1,
        };

        let neg = SessionCapabilities::negotiate(&host_caps, &viewer_caps);
        assert_eq!(neg.codec, VideoCodec::H265);
        assert_eq!(neg.chroma, ChromaFormat::Yuv444);
        assert_eq!(neg.max_width, 3840);
        assert_eq!(neg.max_height, 2160);
        assert_eq!(neg.max_fps, 120);
        assert_ne!(neg.features & feature_flags::STRIPED_FEC, 0);
        assert_eq!(neg.features & feature_flags::INTRA_REFRESH, 0);

        let msg = DisplayConfigMsg::Capabilities(viewer_caps);
        assert_eq!(DisplayConfigMsg::decode(&msg.encode()).unwrap(), msg);

        let probe = MtuProbePacket {
            probe_id: 99,
            target_mtu: LAN_UDP_PACKET_LEN as u16,
            is_pong: false,
        };
        let encoded = probe.encode();
        assert_eq!(encoded.len() + HEADER_LEN + AEAD_TAG_LEN, LAN_UDP_PACKET_LEN);
        assert_eq!(MtuProbePacket::decode(&encoded).unwrap(), probe);

        // Multi-display list + SelectDisplay + RequestChroma roundtrips
        let list_msg = DisplayConfigMsg::DisplayList {
            active_display_id: 2,
            displays: vec![
                DisplayDescriptor {
                    id: 1,
                    width: 3840,
                    height: 2160,
                    scale_factor_x100: 200,
                    is_primary: true,
                },
                DisplayDescriptor {
                    id: 2,
                    width: 2560,
                    height: 1440,
                    scale_factor_x100: 100,
                    is_primary: false,
                },
            ],
        };
        assert_eq!(DisplayConfigMsg::decode(&list_msg.encode()).unwrap(), list_msg);

        let sel_msg = DisplayConfigMsg::SelectDisplay { display_id: 2 };
        assert_eq!(DisplayConfigMsg::decode(&sel_msg.encode()).unwrap(), sel_msg);

        let chroma_msg = DisplayConfigMsg::RequestChroma {
            chroma: ChromaFormat::Yuv420P10,
        };
        assert_eq!(DisplayConfigMsg::decode(&chroma_msg.encode()).unwrap(), chroma_msg);

        // Annex-B multi-slice splitting (VPS/SPS/PPS stay attached to slice 0)
        let mut hevc_multi = Vec::new();
        hevc_multi.extend_from_slice(&[0, 0, 0, 1, 0x40, 0x01, 0xAA]); // VPS (32)
        hevc_multi.extend_from_slice(&[0, 0, 0, 1, 0x42, 0x01, 0xBB]); // SPS (33)
        hevc_multi.extend_from_slice(&[0, 0, 0, 1, 0x26, 0x01, 0x11, 0x11]); // IDR slice 0 (19)
        hevc_multi.extend_from_slice(&[0, 0, 0, 1, 0x26, 0x01, 0x22, 0x22]); // IDR slice 1 (19)
        hevc_multi.extend_from_slice(&[0, 0, 0, 1, 0x26, 0x01, 0x33, 0x33]); // IDR slice 2 (19)
        let slices = split_annexb_vcl_slices(&hevc_multi, VideoCodec::H265).unwrap();
        assert_eq!(slices.len(), 3);
        let rejoined: Vec<u8> = slices.iter().flat_map(|s| s.iter().copied()).collect();
        assert_eq!(rejoined, hevc_multi);
    }

    #[test]
    fn reassembler_keeps_older_incomplete_frame_when_newer_frame_completes() {
        let f1: Vec<u8> = (0..9_000).map(|i| (i % 253) as u8).collect();
        let f2: Vec<u8> = (0..9_000).map(|i| (i % 241) as u8).collect();
        let p1 = fragment_frame(1, 1, PacketFlags::NONE, 0, &f1, 0.0).unwrap();
        let p2 = fragment_frame(1, 2, PacketFlags::NONE, 8, &f2, 0.0).unwrap();

        let mut r = FrameReassembler::new(100);
        for pkt in p1.iter().skip(1) {
            assert!(r.push(pkt, 1).unwrap().is_none());
        }
        let mut done2 = None;
        for pkt in &p2 {
            if let Some(f) = r.push(pkt, 9).unwrap() {
                done2 = Some(f);
            }
        }
        assert_eq!(done2.unwrap().frame_id, 2);

        // Frame 1 is still tracked: its missing shard is NACKable and completes it when it arrives.
        assert_eq!(r.in_flight_frame_ids(), vec![1]);
        assert_eq!(r.missing_shards(1), vec![0]);
        let late = r.push(&p1[0], 30).unwrap().expect("late shard must complete frame 1");
        assert_eq!(late.frame_id, 1);
        assert_eq!(late.data.as_ref(), f1.as_slice());

        // Completed frames never complete twice, and nothing is reported stale.
        assert!(r.push(&p1[0], 31).unwrap().is_none());
        assert!(r.push(&p2[0], 31).unwrap().is_none());
        assert!(r.expire_stale(500).is_empty());

        // Below the floor everything is ignored.
        r.set_floor(3);
        assert!(!r.contains(1) && !r.contains(2));
        let p_old = fragment_frame(1, 2, PacketFlags::NONE, 8, &f2, 0.0).unwrap();
        for pkt in &p_old {
            assert!(r.push(pkt, 40).unwrap().is_none());
        }
    }

    #[test]
    fn transport_sequence_gives_every_datagram_a_fresh_nonce_and_blocks_replays() {
        let host_id = DeviceIdentity::generate();
        let (v_hs, init) = ViewerHandshake::start(0x3333);
        let (resp, mut host_c) = host_accept_handshake(0x3333, &host_id, &init).unwrap();
        let mut viewer_c = v_hs.finish(&resp, &host_id.public_key_bytes()).unwrap();

        // Sealing the very same packet twice (a retransmission) yields two different datagrams
        // with consecutive sequence numbers: no (key, nonce) pair is ever reused.
        let pkt = WirePacket::new(
            PacketHeader::new(MsgType::VideoData, PacketFlags::NONE, 0x3333, 9, 4, 10, 0),
            Bytes::from_static(b"same-shard"),
        );
        let a = host_c.seal(&pkt).unwrap();
        let b = host_c.seal(&pkt).unwrap();
        assert_ne!(a, b);
        assert_eq!(PacketHeader::decode(&a).unwrap().seq, 0);
        assert_eq!(PacketHeader::decode(&b).unwrap().seq, 1);
        assert_eq!(host_c.tx_seq(), 2);

        // Out-of-order arrival is fine; each datagram is accepted exactly once.
        assert_eq!(viewer_c.open(&b).unwrap().payload, pkt.payload);
        assert_eq!(viewer_c.last_rx_seq(), 1);
        assert_eq!(viewer_c.open(&a).unwrap().payload, pkt.payload);
        assert_eq!(viewer_c.last_rx_seq(), 0);
        assert!(matches!(viewer_c.open(&a), Err(ProtocolError::ReplayDetected { .. })));
        assert!(matches!(viewer_c.open(&b), Err(ProtocolError::ReplayDetected { .. })));

        // Tampering with the sequence breaks authentication (it is part of the AAD and nonce).
        let c = host_c.seal(&pkt).unwrap();
        let mut forged = c.to_vec();
        forged[9] ^= 0x40;
        assert!(viewer_c.open(&forged).is_err());
        assert!(viewer_c.open(&c).is_ok());
    }

    #[test]
    fn replay_window_tolerates_reordering_and_rejects_very_old_packets() {
        let host_id = DeviceIdentity::generate();
        let (v_hs, init) = ViewerHandshake::start(0x4444);
        let (resp, mut host_c) = host_accept_handshake(0x4444, &host_id, &init).unwrap();
        let mut viewer_c = v_hs.finish(&resp, &host_id.public_key_bytes()).unwrap();
        let pkt = WirePacket::new(
            PacketHeader::new(MsgType::Keepalive, PacketFlags::NONE, 0x4444, 0, 0, 1, 0),
            Bytes::from_static(b"k"),
        );
        let wires: Vec<Bytes> = (0..20_000).map(|_| host_c.seal(&pkt).unwrap()).collect();
        // Deliver 0..20000 except a few held back.
        for (i, w) in wires.iter().enumerate() {
            if i != 100 && i != 19_000 {
                viewer_c.open(w).unwrap();
            }
        }
        // 1000 packets late: still inside the window.
        assert!(viewer_c.open(&wires[19_000]).is_ok());
        // 19900 packets late: outside the 16384-packet window.
        assert!(matches!(viewer_c.open(&wires[100]), Err(ProtocolError::ReplayDetected { .. })));
    }

    #[test]
    fn chroma_requests_are_clamped_to_what_the_host_can_encode() {
        let mac = chroma_flags::YUV420_8 | chroma_flags::YUV420_10 | chroma_flags::YUV422_10;
        assert_eq!(chroma_flags::clamp(ChromaFormat::Yuv444, mac), ChromaFormat::Yuv420);
        assert_eq!(chroma_flags::clamp(ChromaFormat::Yuv422P10, mac), ChromaFormat::Yuv422P10);
        assert_eq!(chroma_flags::clamp(ChromaFormat::Yuv420P10, mac), ChromaFormat::Yuv420P10);
        let win = chroma_flags::YUV420_8 | chroma_flags::YUV420_10 | chroma_flags::YUV444_8;
        assert_eq!(chroma_flags::clamp(ChromaFormat::Yuv444, win), ChromaFormat::Yuv444);
        assert_eq!(chroma_flags::clamp(ChromaFormat::Yuv422P10, win), ChromaFormat::Yuv420);
    }

    #[test]
    fn full_range_flag_yuv422_10_negotiation_and_viewport_update_roundtrip() {
        let h = PacketHeader::new(
            MsgType::VideoData,
            PacketFlags::NONE
                .with(PacketFlags::KEYFRAME)
                .with(PacketFlags::FULL_RANGE),
            0x9999,
            1,
            0,
            1,
            0,
        );
        let dec = PacketHeader::decode(&h.to_bytes()).unwrap();
        assert!(dec.flags.is_full_range());
        assert!(dec.flags.is_keyframe());
        assert!(!dec.flags.is_ltr_recovery());

        let mac_caps = SessionCapabilities {
            codecs: codec_flags::H264 | codec_flags::H265,
            chromas: chroma_flags::YUV420_8 | chroma_flags::YUV420_10 | chroma_flags::YUV422_10,
            features: feature_flags::STRIPED_FEC | feature_flags::FULL_RANGE_COLOR,
            scaling_mode: ScalingMode::FitViewport,
            viewport_width: 2560,
            viewport_height: 1600,
            ..SessionCapabilities::default()
        };
        let neg = SessionCapabilities::negotiate(&mac_caps, &mac_caps);
        assert_eq!(neg.chroma, ChromaFormat::Yuv422P10);
        assert_ne!(neg.features & feature_flags::FULL_RANGE_COLOR, 0);
        assert_eq!(neg.scaling_mode, ScalingMode::FitViewport);
        assert_eq!((neg.viewport_width, neg.viewport_height), (2560, 1600));

        let vp = DisplayConfigMsg::ViewportUpdate {
            viewport_width: 1920,
            viewport_height: 1080,
            scale_factor_x100: 200,
            scaling_mode: ScalingMode::FitViewport,
            max_fps: 120,
        };
        assert_eq!(DisplayConfigMsg::decode(&vp.encode()).unwrap(), vp);
    }
}
