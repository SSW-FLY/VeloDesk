use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use clap::Parser;
use dashmap::DashMap;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::mpsc;
use tracing::{info, warn};
use velodesk_protocol::{RelayBindPacket, HEADER_LEN};
use velodesk_transport::{
    bind_tuned_udp_socket, build_stun_binding_response, parse_stun_binding_request,
    HIGH_UDP_SOCKET_BUF_BYTES,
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
    limiter: TokenBucket,
    last_active_secs: AtomicU64,
}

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

/// Authenticated sharded lock-free blind UDP relay: forwards encrypted VeloProto datagrams by SessionID.
async fn run_udp_relay(bind: SocketAddr, secret: [u8; 32]) {
    let sock = match bind_tuned_udp_socket(bind, HIGH_UDP_SOCKET_BUF_BYTES) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            warn!(%bind, error = %e, "failed to bind tuned UDP relay socket");
            return;
        }
    };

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

    let mut buf = [0u8; 2048];
    loop {
        let Ok((n, src)) = sock.recv_from(&mut buf).await else {
            continue;
        };
        forward_udp_datagram(&sock, &sessions, &secret, &buf[..n], src).await;

        // Opportunistic non-blocking drain batch to amortize async scheduler wakeups under 4K load.
        for _ in 0..32 {
            match sock.try_recv_from(&mut buf) {
                Ok((m, peer)) => {
                    forward_udp_datagram(&sock, &sessions, &secret, &buf[..m], peer).await;
                }
                Err(_) => break,
            }
        }
    }
}

async fn forward_udp_datagram(
    sock: &UdpSocket,
    sessions: &DashMap<u32, UdpSessionSlot>,
    secret: &[u8; 32],
    pkt: &[u8],
    src: SocketAddr,
) {
    // 1. Check for 37-byte authenticated RelayBindPacket.
    if let Some(bind_pkt) = RelayBindPacket::decode(pkt) {
        let now = now_unix();
        if !bind_pkt.token.verify(secret, now) {
            warn!(%src, session_id = bind_pkt.token.session_id, "rejected invalid/expired relay token");
            return;
        }
        let sid = bind_pkt.token.session_id;
        let mut slot = sessions.entry(sid).or_insert_with(|| UdpSessionSlot {
            viewer: None,
            host: None,
            limiter: TokenBucket::new(bind_pkt.token.max_bps),
            last_active_secs: AtomicU64::new(now),
        });
        if bind_pkt.is_host {
            slot.host = Some(src);
        } else {
            slot.viewer = Some(src);
        }
        slot.last_active_secs.store(now, Ordering::Relaxed);
        drop(slot);
        let _ = sock.send_to(&RelayBindPacket::ACK_MAGIC, src).await;
        info!(session_id = sid, is_host = bind_pkt.is_host, %src, "UDP relay peer bound");
        return;
    }

    // 2. Blind encrypted media/control forwarding (SessionID sits at bytes 2..6 of VeloProto header!).
    if pkt.len() < HEADER_LEN {
        return;
    }
    let session_id = u32::from_be_bytes([pkt[2], pkt[3], pkt[4], pkt[5]]);
    let dst = if let Some(mut slot) = sessions.get_mut(&session_id) {
        slot.last_active_secs.store(now_unix(), Ordering::Relaxed);
        if !slot.limiter.allow(pkt.len()) {
            None
        } else if slot.viewer == Some(src) {
            slot.host
        } else if slot.host == Some(src) {
            slot.viewer
        } else {
            None
        }
    } else {
        None
    };

    if let Some(peer_addr) = dst {
        let _ = sock.send_to(pkt, peer_addr).await;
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
