use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use clap::Parser;
use dashmap::DashMap;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::mpsc;
use tracing::{info, warn};
use velodesk_protocol::{RelayBindPacket, HEADER_LEN};
use velodesk_transport::{
    bind_tuned_udp_socket_reuseport, build_stun_binding_response, parse_stun_binding_request,
    BatchSocket, RecvBatch, HIGH_UDP_SOCKET_BUF_BYTES,
};

#[derive(Parser, Debug, Clone)]
#[command(name = "velodesk-relay", about = "VeloDesk STUN + Authenticated Blind UDP/TCP Relay")]
struct Args {
    /// RFC 5389 STUN UDP listen address (for IPv4 NAT reflexive discovery).
    #[arg(long, env = "VELODESK_STUN_BIND", default_value = "0.0.0.0:3478")]
    stun_bind: SocketAddr,

    /// Blind UDP relay listen address (zero-overhead forwarding by SessionID).
    #[arg(long, env = "VELODESK_UDP_RELAY_BIND", default_value = "0.0.0.0:3479")]
    udp_bind: SocketAddr,

    /// TCP/TLS-443 fallback relay listen address (for UDP-blocked corporate firewalls).
    #[arg(long, env = "VELODESK_TCP_RELAY_BIND", default_value = "0.0.0.0:18444")]
    tcp_bind: SocketAddr,

    /// Shared secret matching velodesk-signaling (prevents unauthorized freeloading).
    #[arg(long, env = "VELODESK_RELAY_SECRET", default_value = "change-me-in-production")]
    relay_secret: String,
}

/// Token-bucket per-session rate limiter (protects relay server bandwidth budget).
struct TokenBucket {
    bytes_per_sec: f64,
    capacity_bytes: f64,
    tokens: f64,
    last_refill: Instant,
}

impl TokenBucket {
    fn new(max_bps: u32) -> Self {
        let bytes_per_sec = (max_bps as f64 / 8.0).max(64_000.0);
        // Allow 500ms burst headroom (min 512 KB) so 4K IDR / refinement frames never tail-drop.
        let capacity_bytes = (bytes_per_sec * 0.50).max(512_000.0);
        Self {
            bytes_per_sec,
            capacity_bytes,
            tokens: capacity_bytes,
            last_refill: Instant::now(),
        }
    }

    fn allow(&mut self, bytes: usize) -> bool {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_refill).as_secs_f64();
        self.last_refill = now;
        self.tokens = (self.tokens + elapsed * self.bytes_per_sec).min(self.capacity_bytes);
        if self.tokens >= bytes as f64 {
            self.tokens -= bytes as f64;
            true
        } else {
            false
        }
    }
}

struct UdpSessionSlot {
    viewer: Option<SocketAddr>,
    host: Option<SocketAddr>,
    /// Last time (unix secs) each bound address sent traffic: an active address is pinned.
    viewer_seen_secs: u64,
    host_seen_secs: u64,
    limiter: TokenBucket,
    last_active_secs: AtomicU64,
}

/// A bound peer address that sent traffic within this window cannot be replaced by a bind from
/// another address. Relay tokens travel in the clear, so without this an on-path observer could
/// replay one to redirect the session (it still could not decrypt it). Legitimate NAT rebinding
/// leaves the old address silent, so the new bind is accepted once this window passes.
const REBIND_GRACE_SECS: u64 = 5;

type TcpPeerTx = mpsc::Sender<Vec<u8>>;

struct TcpSessionSlot {
    viewer: Option<TcpPeerTx>,
    host: Option<TcpPeerTx>,
    limiter: TokenBucket,
    last_active_secs: AtomicU64,
}

fn derive_secret(raw: &str) -> [u8; 32] {
    if let Ok(bytes) = hex::decode(raw) {
        if bytes.len() == 32 {
            let mut out = [0u8; 32];
            out.copy_from_slice(&bytes);
            return out;
        }
    }
    *blake3::hash(raw.as_bytes()).as_bytes()
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .init();

    let args = Args::parse();
    let secret = derive_secret(&args.relay_secret);

    info!(
        stun = %args.stun_bind,
        udp_relay = %args.udp_bind,
        tcp_relay = %args.tcp_bind,
        "VeloDesk STUN + Lock-Free Authenticated Relay starting"
    );

    let stun_handle = tokio::spawn(run_stun_server(args.stun_bind));
    let udp_handle = tokio::spawn(run_udp_relay(args.udp_bind, secret));
    let tcp_handle = tokio::spawn(run_tcp_relay(args.tcp_bind, secret));

    tokio::try_join!(stun_handle, udp_handle, tcp_handle)?;
    Ok(())
}

/// Minimal RFC 5389 STUN server returning public `XOR-MAPPED-ADDRESS`.
async fn run_stun_server(bind: SocketAddr) {
    let sock = match UdpSocket::bind(bind).await {
        Ok(s) => s,
        Err(e) => {
            warn!(%bind, error = %e, "failed to bind STUN socket");
            return;
        }
    };
    let mut buf = [0u8; 512];
    loop {
        if let Ok((n, src)) = sock.recv_from(&mut buf).await {
            if let Some(tx_id) = parse_stun_binding_request(&buf[..n]) {
                let resp = build_stun_binding_response(&tx_id, src);
                let _ = sock.send_to(&resp, src).await;
            }
        }
    }
}

/// Authenticated blind UDP relay: forwards encrypted VeloProto datagrams by SessionID.
///
/// On Linux it runs one worker per core on `SO_REUSEPORT` sockets (the kernel pins each flow to a
/// worker); each worker reads with `recvmmsg`/GRO and sends runs of datagrams for the same peer as
/// one GSO batch.
async fn run_udp_relay(bind: SocketAddr, secret: [u8; 32]) {
    let sessions: Arc<DashMap<u32, UdpSessionSlot>> = Arc::new(DashMap::with_capacity(256));

    // Idle session reaper (evicts after 60s of inactivity).
    let reaper_sessions = sessions.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(20));
        loop {
            tick.tick().await;
            let now = now_unix();
            reaper_sessions
                .retain(|_, s| now.saturating_sub(s.last_active_secs.load(Ordering::Relaxed)) < 60);
        }
    });

    let workers = if cfg!(target_os = "linux") {
        std::thread::available_parallelism().map_or(1, |n| n.get()).min(8)
    } else {
        1
    };
    let mut handles = Vec::new();
    for w in 0..workers {
        let sock = match bind_tuned_udp_socket_reuseport(bind, HIGH_UDP_SOCKET_BUF_BYTES) {
            Ok(s) => Arc::new(s),
            Err(e) => {
                warn!(%bind, worker = w, error = %e, "failed to bind UDP relay socket");
                continue;
            }
        };
        handles.push(tokio::spawn(udp_relay_worker(sock, sessions.clone(), secret)));
    }
    info!(%bind, workers = handles.len(), "UDP relay workers running");
    for h in handles {
        let _ = h.await;
    }
}

async fn udp_relay_worker(
    sock: Arc<UdpSocket>,
    sessions: Arc<DashMap<u32, UdpSessionSlot>>,
    secret: [u8; 32],
) {
    let batch_sock = match BatchSocket::new(sock) {
        Ok(b) => b,
        Err(e) => {
            warn!(error = %e, "UDP batch socket setup failed");
            return;
        }
    };
    let mut rx = RecvBatch::new(batch_sock.gro_segments());
    let mut forwards: Vec<(SocketAddr, Bytes)> = Vec::with_capacity(64);
    let mut replies: Vec<SocketAddr> = Vec::new();
    loop {
        if batch_sock.recv(&mut rx).await.is_err() {
            continue;
        }
        let now = now_unix();
        rx.for_each(|pkt, src| match route_udp_datagram(&sessions, &secret, pkt, src, now) {
            RelayAction::Forward(dst) => forwards.push((dst, Bytes::copy_from_slice(pkt))),
            RelayAction::AckBind(to) => replies.push(to),
            RelayAction::Drop => {}
        });
        for to in replies.drain(..) {
            let _ = batch_sock
                .send_all(to, &[Bytes::from_static(&RelayBindPacket::ACK_MAGIC)])
                .await;
        }
        // Group consecutive datagrams per destination so they can leave as one GSO send.
        let mut i = 0;
        while i < forwards.len() {
            let dst = forwards[i].0;
            let mut j = i + 1;
            while j < forwards.len() && forwards[j].0 == dst {
                j += 1;
            }
            let run: Vec<Bytes> = forwards[i..j].iter().map(|(_, b)| b.clone()).collect();
            let _ = batch_sock.send_all(dst, &run).await;
            i = j;
        }
        forwards.clear();
    }
}

#[derive(Debug, PartialEq, Eq)]
enum RelayAction {
    Forward(SocketAddr),
    AckBind(SocketAddr),
    Drop,
}

fn route_udp_datagram(
    sessions: &DashMap<u32, UdpSessionSlot>,
    secret: &[u8; 32],
    pkt: &[u8],
    src: SocketAddr,
    now: u64,
) -> RelayAction {
    // 1. Authenticated RelayBindPacket.
    if let Some(bind_pkt) = RelayBindPacket::decode(pkt) {
        if !bind_pkt.token.verify(secret, now) {
            warn!(%src, session_id = bind_pkt.token.session_id, "rejected invalid/expired relay token");
            return RelayAction::Drop;
        }
        let sid = bind_pkt.token.session_id;
        let mut slot = sessions.entry(sid).or_insert_with(|| UdpSessionSlot {
            viewer: None,
            host: None,
            viewer_seen_secs: 0,
            host_seen_secs: 0,
            limiter: TokenBucket::new(bind_pkt.token.max_bps),
            last_active_secs: AtomicU64::new(now),
        });
        let (bound, seen) = if bind_pkt.is_host {
            (slot.host, slot.host_seen_secs)
        } else {
            (slot.viewer, slot.viewer_seen_secs)
        };
        if bound.is_some_and(|b| b != src) && now.saturating_sub(seen) < REBIND_GRACE_SECS {
            warn!(session_id = sid, is_host = bind_pkt.is_host, %src, "rejected rebind of an active relay peer");
            return RelayAction::Drop;
        }
        if bind_pkt.is_host {
            slot.host = Some(src);
            slot.host_seen_secs = now;
        } else {
            slot.viewer = Some(src);
            slot.viewer_seen_secs = now;
        }
        slot.last_active_secs.store(now, Ordering::Relaxed);
        drop(slot);
        info!(session_id = sid, is_host = bind_pkt.is_host, %src, "UDP relay peer bound");
        return RelayAction::AckBind(src);
    }

    // 2. Blind encrypted forwarding (SessionID sits at bytes 2..6 of the VeloProto header).
    if pkt.len() < HEADER_LEN {
        return RelayAction::Drop;
    }
    let session_id = u32::from_be_bytes([pkt[2], pkt[3], pkt[4], pkt[5]]);
    let Some(mut slot) = sessions.get_mut(&session_id) else {
        return RelayAction::Drop;
    };
    slot.last_active_secs.store(now, Ordering::Relaxed);
    let dst = if slot.viewer == Some(src) {
        slot.viewer_seen_secs = now;
        slot.host
    } else if slot.host == Some(src) {
        slot.host_seen_secs = now;
        slot.viewer
    } else {
        None
    };
    match dst {
        Some(d) if slot.limiter.allow(pkt.len()) => RelayAction::Forward(d),
        _ => RelayAction::Drop,
    }
}

/// TCP/TLS-443 fallback relay for strict enterprise networks blocking all UDP.
async fn run_tcp_relay(bind: SocketAddr, secret: [u8; 32]) {
    let listener = match TcpListener::bind(bind).await {
        Ok(l) => l,
        Err(e) => {
            warn!(%bind, error = %e, "failed to bind TCP fallback relay");
            return;
        }
    };
    let sessions: Arc<DashMap<u32, TcpSessionSlot>> = Arc::new(DashMap::with_capacity(64));

    loop {
        let Ok((stream, peer_addr)) = listener.accept().await else {
            continue;
        };
        let _ = stream.set_nodelay(true);
        let map = sessions.clone();
        tokio::spawn(async move {
            let _ = handle_tcp_peer(stream, peer_addr, secret, map).await;
        });
    }
}

async fn handle_tcp_peer(
    stream: TcpStream,
    peer_addr: SocketAddr,
    secret: [u8; 32],
    sessions: Arc<DashMap<u32, TcpSessionSlot>>,
) -> std::io::Result<()> {
    let (mut reader, mut writer) = stream.into_split();

    let mut bind_buf = [0u8; RelayBindPacket::WIRE_LEN];
    reader.read_exact(&mut bind_buf).await?;
    let Some(bind_pkt) = RelayBindPacket::decode(&bind_buf) else {
        return Ok(());
    };
    let now = now_unix();
    if !bind_pkt.token.verify(&secret, now) {
        warn!(%peer_addr, "rejected invalid TCP relay token");
        return Ok(());
    }
    writer.write_all(&RelayBindPacket::ACK_MAGIC).await?;

    let sid = bind_pkt.token.session_id;
    let is_host = bind_pkt.is_host;
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(512);

    {
        let mut slot = sessions.entry(sid).or_insert_with(|| TcpSessionSlot {
            viewer: None,
            host: None,
            limiter: TokenBucket::new(bind_pkt.token.max_bps),
            last_active_secs: AtomicU64::new(now),
        });
        if is_host {
            slot.host = Some(tx);
        } else {
            slot.viewer = Some(tx);
        }
        slot.last_active_secs.store(now, Ordering::Relaxed);
    }
    info!(session_id = sid, is_host, %peer_addr, "TCP-443 fallback relay peer bound");

    let write_task = tokio::spawn(async move {
        while let Some(frame) = rx.recv().await {
            let len_prefix = (frame.len() as u16).to_be_bytes();
            if writer.write_all(&len_prefix).await.is_err()
                || writer.write_all(&frame).await.is_err()
            {
                break;
            }
        }
    });

    let mut len_buf = [0u8; 2];
    loop {
        if reader.read_exact(&mut len_buf).await.is_err() {
            break;
        }
        let len = u16::from_be_bytes(len_buf) as usize;
        if len == 0 || len > 2048 {
            break;
        }
        let mut payload = vec![0u8; len];
        if reader.read_exact(&mut payload).await.is_err() {
            break;
        }

        let peer_tx = if let Some(mut slot) = sessions.get_mut(&sid) {
            slot.last_active_secs.store(now_unix(), Ordering::Relaxed);
            if slot.limiter.allow(len) {
                if is_host {
                    slot.viewer.clone()
                } else {
                    slot.host.clone()
                }
            } else {
                None
            }
        } else {
            None
        };

        if let Some(dst) = peer_tx {
            let _ = dst.try_send(payload);
        }
    }

    write_task.abort();
    let should_remove = if let Some(mut slot) = sessions.get_mut(&sid) {
        if is_host {
            slot.host = None;
        } else {
            slot.viewer = None;
        }
        slot.host.is_none() && slot.viewer.is_none()
    } else {
        false
    };
    if should_remove {
        sessions.remove(&sid);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use velodesk_protocol::RelayToken;

    fn bind(sessions: &DashMap<u32, UdpSessionSlot>, secret: &[u8; 32], token: RelayToken, is_host: bool, src: SocketAddr, now: u64) -> RelayAction {
        let pkt = RelayBindPacket { is_host, token }.encode();
        route_udp_datagram(sessions, secret, &pkt, src, now)
    }

    fn media(session_id: u32) -> Vec<u8> {
        let mut p = vec![0u8; 200];
        p[0] = 0x10;
        p[2..6].copy_from_slice(&session_id.to_be_bytes());
        p
    }

    #[test]
    fn forwards_between_bound_peers_and_refuses_hijack_of_an_active_peer() {
        let secret = [7u8; 32];
        let sessions = DashMap::new();
        let now = 1_000_000u64;
        let token = RelayToken::issue(&secret, 42, now + 600, 50_000_000);
        let host: SocketAddr = "10.0.0.1:5000".parse().unwrap();
        let viewer: SocketAddr = "10.0.0.2:6000".parse().unwrap();
        let attacker: SocketAddr = "10.6.6.6:6666".parse().unwrap();

        assert_eq!(bind(&sessions, &secret, token, true, host, now), RelayAction::AckBind(host));
        assert_eq!(bind(&sessions, &secret, token, false, viewer, now), RelayAction::AckBind(viewer));
        assert_eq!(route_udp_datagram(&sessions, &secret, &media(42), host, now), RelayAction::Forward(viewer));
        assert_eq!(route_udp_datagram(&sessions, &secret, &media(42), viewer, now), RelayAction::Forward(host));
        assert_eq!(route_udp_datagram(&sessions, &secret, &media(42), attacker, now), RelayAction::Drop);

        // A replayed token from another address cannot steal the viewer slot while it is active.
        assert_eq!(bind(&sessions, &secret, token, false, attacker, now + 1), RelayAction::Drop);
        assert_eq!(route_udp_datagram(&sessions, &secret, &media(42), host, now + 1), RelayAction::Forward(viewer));

        // Forged tokens are rejected outright.
        let forged = RelayToken::issue(&[9u8; 32], 42, now + 600, 50_000_000);
        assert_eq!(bind(&sessions, &secret, forged, true, attacker, now + 1), RelayAction::Drop);
    }

    #[test]
    fn silent_peer_can_rebind_from_a_new_address_after_nat_rebinding() {
        let secret = [7u8; 32];
        let sessions = DashMap::new();
        let now = 2_000_000u64;
        let token = RelayToken::issue(&secret, 77, now + 600, 50_000_000);
        let host: SocketAddr = "10.0.0.1:5000".parse().unwrap();
        let viewer_old: SocketAddr = "10.0.0.2:6000".parse().unwrap();
        let viewer_new: SocketAddr = "10.0.0.2:6001".parse().unwrap();
        bind(&sessions, &secret, token, true, host, now);
        bind(&sessions, &secret, token, false, viewer_old, now);
        // The old mapping went quiet (NAT rebinding): the new address takes over.
        let later = now + REBIND_GRACE_SECS + 1;
        assert_eq!(bind(&sessions, &secret, token, false, viewer_new, later), RelayAction::AckBind(viewer_new));
        assert_eq!(route_udp_datagram(&sessions, &secret, &media(77), host, later), RelayAction::Forward(viewer_new));
    }

    #[tokio::test]
    async fn relay_worker_forwards_a_burst_of_frames_in_order() {
        let secret = [3u8; 32];
        let sessions = Arc::new(DashMap::new());
        let relay_sock = Arc::new(bind_tuned_udp_socket_reuseport("127.0.0.1:0".parse().unwrap(), HIGH_UDP_SOCKET_BUF_BYTES).unwrap());
        let relay_addr = relay_sock.local_addr().unwrap();
        tokio::spawn(udp_relay_worker(relay_sock, sessions.clone(), secret));

        let host = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let viewer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let token = RelayToken::issue(&secret, 5, now_unix() + 600, 400_000_000);
        let mut ack = [0u8; 16];
        for (sock, is_host) in [(&host, true), (&viewer, false)] {
            sock.send_to(&RelayBindPacket { is_host, token }.encode(), relay_addr).await.unwrap();
            let (n, _) = tokio::time::timeout(Duration::from_secs(2), sock.recv_from(&mut ack)).await.unwrap().unwrap();
            assert_eq!(&ack[..n], &RelayBindPacket::ACK_MAGIC);
        }

        let mut sent = Vec::new();
        for i in 0..300u32 {
            let mut p = media(5);
            p.resize(1200, 0);
            p[10..14].copy_from_slice(&i.to_be_bytes());
            host.send_to(&p, relay_addr).await.unwrap();
            sent.push(p);
        }
        let mut buf = [0u8; 2048];
        let mut got = 0usize;
        while got < sent.len() {
            let (n, _) = tokio::time::timeout(Duration::from_secs(2), viewer.recv_from(&mut buf)).await.expect("forwarded datagram").unwrap();
            assert_eq!(&buf[..n], sent[got].as_slice(), "datagram {got} out of order or corrupted");
            got += 1;
        }
    }
}
