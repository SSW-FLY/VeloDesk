use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::{BufMut, BytesMut};
use rand::RngCore;
use tokio::net::UdpSocket;
use velodesk_protocol::{
    CandidateKind, IceCandidate, MsgType, PacketFlags, PacketHeader, PunchPacket, WirePacket,
};

use crate::error::{Result, TransportError};

// RFC 5389 STUN constants
const STUN_BINDING_REQUEST: u16 = 0x0001;
const STUN_BINDING_RESPONSE: u16 = 0x0101;
const STUN_MAGIC_COOKIE: u32 = 0x2112_A442;
const ATTR_MAPPED_ADDRESS: u16 = 0x0001;
const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;

/// Builds a 20-byte RFC 5389 STUN Binding Request and returns `(bytes, transaction_id)`.
pub fn build_stun_binding_request() -> ([u8; 20], [u8; 12]) {
    let mut tx_id = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut tx_id);
    let mut buf = [0u8; 20];
    buf[0..2].copy_from_slice(&STUN_BINDING_REQUEST.to_be_bytes());
    buf[2..4].copy_from_slice(&0u16.to_be_bytes()); // message length = 0
    buf[4..8].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    buf[8..20].copy_from_slice(&tx_id);
    (buf, tx_id)
}

/// Checks whether a UDP datagram looks like an RFC 5389 STUN Binding Request and extracts `tx_id`.
pub fn parse_stun_binding_request(buf: &[u8]) -> Option<[u8; 12]> {
    if buf.len() < 20 {
        return None;
    }
    let msg_type = u16::from_be_bytes([buf[0], buf[1]]);
    let cookie = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
    if msg_type != STUN_BINDING_REQUEST || cookie != STUN_MAGIC_COOKIE {
        return None;
    }
    let mut tx_id = [0u8; 12];
    tx_id.copy_from_slice(&buf[8..20]);
    Some(tx_id)
}

/// Builds an RFC 5389 STUN Binding Response with `XOR-MAPPED-ADDRESS` (reused by our Step 2 server!).
pub fn build_stun_binding_response(tx_id: &[u8; 12], peer: SocketAddr) -> Vec<u8> {
    let mut attr = BytesMut::with_capacity(24);
    match peer {
        SocketAddr::V4(v4) => {
            attr.put_u16(ATTR_XOR_MAPPED_ADDRESS);
            attr.put_u16(8);
            attr.put_u8(0);
            attr.put_u8(0x01); // IPv4 family
            let xport = v4.port() ^ ((STUN_MAGIC_COOKIE >> 16) as u16);
            attr.put_u16(xport);
            let xaddr = u32::from(*v4.ip()) ^ STUN_MAGIC_COOKIE;
            attr.put_u32(xaddr);
        }
        SocketAddr::V6(v6) => {
            attr.put_u16(ATTR_XOR_MAPPED_ADDRESS);
            attr.put_u16(20);
            attr.put_u8(0);
            attr.put_u8(0x02); // IPv6 family
            let xport = v6.port() ^ ((STUN_MAGIC_COOKIE >> 16) as u16);
            attr.put_u16(xport);
            let mut mask = [0u8; 16];
            mask[0..4].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
            mask[4..16].copy_from_slice(tx_id);
            let octets = v6.ip().octets();
            for i in 0..16 {
                attr.put_u8(octets[i] ^ mask[i]);
            }
        }
    }

    let mut out = BytesMut::with_capacity(20 + attr.len());
    out.put_u16(STUN_BINDING_RESPONSE);
    out.put_u16(attr.len() as u16);
    out.put_u32(STUN_MAGIC_COOKIE);
    out.put_slice(tx_id);
    out.put_slice(&attr);
    out.to_vec()
}

/// Parses an RFC 5389 STUN Binding Response, verifying `expected_tx_id` and returning the public SocketAddr.
pub fn parse_stun_binding_response(buf: &[u8], expected_tx_id: &[u8; 12]) -> Result<SocketAddr> {
    if buf.len() < 20 {
        return Err(TransportError::Stun("response shorter than 20 bytes"));
    }
    let msg_type = u16::from_be_bytes([buf[0], buf[1]]);
    let msg_len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
    let cookie = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
    if msg_type != STUN_BINDING_RESPONSE || cookie != STUN_MAGIC_COOKIE {
        return Err(TransportError::Stun("not a valid STUN binding response"));
    }
    if &buf[8..20] != expected_tx_id {
        return Err(TransportError::Stun("transaction ID mismatch"));
    }
    let end = (20 + msg_len).min(buf.len());
    let mut pos = 20;
    let mut fallback_mapped: Option<SocketAddr> = None;

    while pos + 4 <= end {
        let attr_type = u16::from_be_bytes([buf[pos], buf[pos + 1]]);
        let attr_len = u16::from_be_bytes([buf[pos + 2], buf[pos + 3]]) as usize;
        pos += 4;
        if pos + attr_len > end {
            break;
        }
        let val = &buf[pos..pos + attr_len];
        if attr_type == ATTR_XOR_MAPPED_ADDRESS {
            if let Some(addr) = decode_address_attr(val, expected_tx_id, true) {
                return Ok(addr);
            }
        } else if attr_type == ATTR_MAPPED_ADDRESS {
            fallback_mapped = decode_address_attr(val, expected_tx_id, false);
        }
        // STUN attributes are padded to 4-byte boundaries.
        pos += (attr_len + 3) & !3;
    }

    fallback_mapped.ok_or(TransportError::Stun("no MAPPED-ADDRESS attribute found"))
}

fn decode_address_attr(val: &[u8], tx_id: &[u8; 12], xor: bool) -> Option<SocketAddr> {
    if val.len() < 8 {
        return None;
    }
    let family = val[1];
    let raw_port = u16::from_be_bytes([val[2], val[3]]);
    let port = if xor {
        raw_port ^ ((STUN_MAGIC_COOKIE >> 16) as u16)
    } else {
        raw_port
    };
    match family {
        0x01 if val.len() >= 8 => {
            let raw_ip = u32::from_be_bytes([val[4], val[5], val[6], val[7]]);
            let ip = if xor {
                raw_ip ^ STUN_MAGIC_COOKIE
            } else {
                raw_ip
            };
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::from(ip)), port))
        }
        0x02 if val.len() >= 20 => {
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&val[4..20]);
            if xor {
                let mut mask = [0u8; 16];
                mask[0..4].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
                mask[4..16].copy_from_slice(tx_id);
                for i in 0..16 {
                    octets[i] ^= mask[i];
                }
            }
            Some(SocketAddr::new(IpAddr::V6(Ipv6Addr::from(octets)), port))
        }
        _ => None,
    }
}

/// Discovers our public IPv4 `(ip:port)` mapping using the **same** UDP socket we will punch & stream on!
pub async fn stun_discover_reflexive(
    socket: &UdpSocket,
    stun_server: SocketAddr,
    timeout: Duration,
) -> Result<SocketAddr> {
    let (req, tx_id) = build_stun_binding_request();
    let deadline = Instant::now() + timeout;
    let mut recv_buf = [0u8; 512];

    for _attempt in 0..3 {
        socket.send_to(&req, stun_server).await?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let step_timeout = remaining.min(Duration::from_millis(350));
        if let Ok(Ok((n, _src))) = tokio::time::timeout(step_timeout, socket.recv_from(&mut recv_buf)).await {
            if let Ok(mapped) = parse_stun_binding_response(&recv_buf[..n], &tx_id) {
                return Ok(mapped);
            }
        }
    }
    Err(TransportError::Stun("STUN discovery timed out"))
}

/// Discovers our local LAN IPv4 address for the bound socket (without transmitting packets).
pub fn discover_local_lan_candidate(bound_port: u16) -> Option<IceCandidate> {
    let probe = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    // Connecting a UDP socket only consults the OS routing table; zero packets are sent.
    probe.connect("101.132.112.12:443").ok()?;
    let local_ip = probe.local_addr().ok()?.ip();
    if local_ip.is_unspecified() || local_ip.is_loopback() {
        return None;
    }
    Some(IceCandidate {
        kind: CandidateKind::Lan,
        addr: SocketAddr::new(local_ip, bound_port),
        priority: 1000,
    })
}

/// Winning candidate selected by parallel UDP hole punching.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectedRoute {
    pub peer_addr: SocketAddr,
    pub kind: CandidateKind,
    pub rtt_ms: u16,
}

/// Performs parallel IPv4 LAN + STUN Reflexive UDP hole punching over the reused `socket`.
/// Both peers call this simultaneously after exchanging their candidate lists via signaling.
///
/// Symmetric termination: once a peer receives its own `PunchPong`, it continues echoing
/// incoming `PunchPing` packets for a 150ms grace window so the remote peer is guaranteed
/// to also converge on the exact same direct P2P route (eliminating split-brain P2P/Relay!).
pub async fn race_udp_hole_punch(
    socket: Arc<UdpSocket>,
    session_id: u32,
    punch_key: [u8; 32],
    peer_candidates: &[IceCandidate],
    relay_fallback: Option<SocketAddr>,
    p2p_race_budget: Duration,
) -> Result<SelectedRoute> {
    let start = Instant::now();
    let mut sent_nonces: HashMap<u64, (SocketAddr, CandidateKind, Instant)> = HashMap::new();
    let mut recv_buf = [0u8; 256];
    let mut punch_interval = tokio::time::interval(Duration::from_millis(50));

    let mut direct_candidates: Vec<IceCandidate> = peer_candidates
        .iter()
        .filter(|c| c.kind != CandidateKind::Relay)
        .cloned()
        .collect();
    direct_candidates.sort_by_key(|c| std::cmp::Reverse(c.priority));

    let mut winner: Option<(SelectedRoute, Instant)> = None;
    let mut echoed_pong_to_winner = false;

    loop {
        if let Some((route, won_at)) = winner {
            // Once we've both won AND echoed a PunchPong back (or 150ms grace elapsed), lock route!
            let grace = if echoed_pong_to_winner {
                Duration::from_millis(40)
            } else {
                Duration::from_millis(160)
            };
            if won_at.elapsed() >= grace {
                return Ok(route);
            }
        } else if start.elapsed() >= p2p_race_budget {
            break;
        }

        tokio::select! {
            _ = punch_interval.tick() => {
                if winner.is_none() {
                    for cand in &direct_candidates {
                        let nonce = rand::thread_rng().next_u64();
                        let punch = PunchPacket::new(&punch_key, session_id, nonce);
                        let pkt = WirePacket::new(
                            PacketHeader::new(MsgType::PunchPing, PacketFlags::NONE, session_id, 0, 0, 1, 0),
                            punch.encode(),
                        );
                        if let Ok(raw) = pkt.encode_plain() {
                            let _ = socket.send_to(&raw, cand.addr).await;
                            sent_nonces.insert(nonce, (cand.addr, cand.kind, Instant::now()));
                        }
                    }
                }
            }
            recv = tokio::time::timeout(Duration::from_millis(30), socket.recv_from(&mut recv_buf)) => {
                if let Ok(Ok((n, src))) = recv {
                    if let Ok(pkt) = WirePacket::decode_plain(&recv_buf[..n]) {
                        match pkt.header.msg_type {
                            MsgType::PunchPing => {
                                if let Ok(ping) = PunchPacket::decode(&pkt.payload) {
                                    if ping.session_id == session_id && ping.verify(&punch_key) {
                                        let pong = WirePacket::new(
                                            PacketHeader::new(MsgType::PunchPong, PacketFlags::NONE, session_id, 0, 0, 1, 0),
                                            ping.encode(),
                                        );
                                        if let Ok(raw) = pong.encode_plain() {
                                            let _ = socket.send_to(&raw, src).await;
                                        }
                                        if let Some((route, _)) = winner {
                                            if route.peer_addr == src {
                                                echoed_pong_to_winner = true;
                                            }
                                        }
                                    }
                                }
                            }
                            MsgType::PunchPong if winner.is_none() => {
                                if let Ok(pong) = PunchPacket::decode(&pkt.payload) {
                                    if pong.session_id == session_id && pong.verify(&punch_key) {
                                        if let Some((_, kind, sent_at)) =
                                            sent_nonces.get(&pong.nonce)
                                        {
                                            let rtt_ms = sent_at
                                                .elapsed()
                                                .as_millis()
                                                .min(u16::MAX as u128)
                                                as u16;
                                            winner = Some((
                                                SelectedRoute {
                                                    peer_addr: src,
                                                    kind: *kind,
                                                    rtt_ms,
                                                },
                                                Instant::now(),
                                            ));
                                        }
                                    }
                                }
                            }
                            MsgType::HandshakeInit if pkt.header.session_id == session_id => {
                                // Remote viewer already won P2P and began E2EE handshake!
                                return Ok(SelectedRoute {
                                    peer_addr: src,
                                    kind: CandidateKind::StunReflexive,
                                    rtt_ms: 5,
                                });
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }

    if let Some(relay) = relay_fallback {
        return Ok(SelectedRoute {
            peer_addr: relay,
            kind: CandidateKind::Relay,
            rtt_ms: 0,
        });
    }
    Err(TransportError::PunchTimeout)
}
